//! Append-only lifecycle journal for opportunity funnel evidence.
//!
//! Records are written by a dedicated thread so callers never wait on disk I/O.
//! The bounded queue deliberately fails visibly if the process produces records
//! faster than the journal can persist them.

use chrono::{SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::Arc;
use tracing::{error, warn};

const JOURNAL_SCHEMA_VERSION: u8 = 1;
const JOURNAL_QUEUE_CAPACITY: usize = 4096;

/// One observed transition or aggregate funnel result.
#[derive(Debug, Clone, Serialize, Default)]
pub struct OpportunityJournalRecord {
    pub stage: String,
    pub outcome: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scan_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub opportunity_id: Option<String>,
    /// Canonical block used as the execution parent, where known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_block: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_hash: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub victim_tx_hash: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint_reference: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_block: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub strategy: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub route: Option<Vec<String>>,
    /// Raw integer token quantities represented as decimal strings.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub amounts_raw: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub calldata_hash: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tx_hash: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metrics: Option<serde_json::Value>,
}

/// A dispatch that was durably accepted but has no durable terminal receipt row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveredDispatch {
    pub tx_hash: String,
    pub opportunity_id: Option<String>,
    pub target_block: u64,
}

impl OpportunityJournalRecord {
    pub fn new(stage: impl Into<String>, outcome: impl Into<String>) -> Self {
        Self {
            stage: stage.into(),
            outcome: outcome.into(),
            ..Self::default()
        }
    }
}

#[derive(Debug, Serialize)]
struct PersistedRecord<'a> {
    schema_version: u8,
    timestamp: String,
    chain_id: u64,
    #[serde(flatten)]
    event: &'a OpportunityJournalRecord,
}

/// Cloneable handle to a bounded, nonblocking append-only JSONL writer.
#[derive(Clone)]
pub struct OpportunityJournal {
    chain_id: u64,
    path: PathBuf,
    sender: SyncSender<JournalMessage>,
    dropped_records: Arc<AtomicU64>,
}

enum JournalMessage {
    Record(OpportunityJournalRecord),
    Durable {
        event: OpportunityJournalRecord,
        acknowledgement: SyncSender<io::Result<()>>,
    },
}

#[derive(Deserialize)]
struct JournalRecoveryRow {
    chain_id: u64,
    stage: String,
    outcome: String,
    tx_hash: Option<String>,
    opportunity_id: Option<String>,
    target_block: Option<u64>,
}

impl OpportunityJournal {
    /// Open `data/opportunity_lifecycle_chain_<chain-id>.jsonl` and start its
    /// dedicated writer thread. Existing files are appended, never truncated.
    pub fn open(chain_id: u64) -> io::Result<Self> {
        let path = PathBuf::from(format!(
            "data/opportunity_lifecycle_chain_{chain_id}.jsonl"
        ));
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .read(true)
            .open(&path)?;
        let file_len = file.metadata()?.len();
        if file_len > 0 {
            file.seek(SeekFrom::End(-1))?;
            let mut last_byte = [0_u8; 1];
            file.read_exact(&mut last_byte)?;
            if last_byte[0] != b'\n' {
                // Isolate a possibly truncated crash-tail from future JSONL rows.
                file.write_all(b"\n")?;
                file.flush()?;
                file.sync_data()?;
            }
            file.seek(SeekFrom::End(0))?;
        }
        let (sender, receiver) = mpsc::sync_channel(JOURNAL_QUEUE_CAPACITY);
        let dropped_records = Arc::new(AtomicU64::new(0));
        let worker_dropped_records = dropped_records.clone();

        std::thread::Builder::new()
            .name(format!("opportunity-journal-{chain_id}"))
            .spawn(move || writer_loop(file, receiver, chain_id, worker_dropped_records))?;

        Ok(Self {
            chain_id,
            path,
            sender,
            dropped_records,
        })
    }

    /// Queue a record without blocking the strategy or dispatch path.
    /// Returns false if the bounded queue is full or the writer has stopped.
    pub fn record(&self, record: OpportunityJournalRecord) -> bool {
        match self.sender.try_send(JournalMessage::Record(record)) {
            Ok(()) => true,
            Err(TrySendError::Full(_)) => {
                self.report_drop("queue_full");
                false
            }
            Err(TrySendError::Disconnected(_)) => {
                self.report_drop("writer_disconnected");
                false
            }
        }
    }

    /// Persist a critical lifecycle transition before returning to its caller.
    /// Unlike `record`, this waits for file flush + sync_data and reports errors.
    pub fn record_durable(&self, record: OpportunityJournalRecord) -> io::Result<()> {
        let (acknowledgement, result) = mpsc::sync_channel(1);
        self.sender
            .send(JournalMessage::Durable {
                event: record,
                acknowledgement,
            })
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "journal writer stopped"))?;
        result
            .recv()
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "journal writer dropped acknowledgement"))?
    }

    /// Rebuild outstanding dispatched transactions from durable JSONL rows.
    /// Invalid or truncated rows are ignored and reported; chain IDs are checked.
    pub fn recover_pending_dispatches(&self) -> io::Result<Vec<RecoveredDispatch>> {
        let file = match File::open(&self.path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };

        recover_pending_dispatches_from(BufReader::new(file), self.chain_id)
    }

    pub fn dropped_records(&self) -> u64 {
        self.dropped_records.load(Ordering::Relaxed)
    }

    pub fn chain_id(&self) -> u64 {
        self.chain_id
    }

    fn report_drop(&self, reason: &'static str) {
        let dropped = self
            .dropped_records
            .fetch_add(1, Ordering::Relaxed)
            .saturating_add(1);
        if dropped == 1 || dropped % 100 == 0 {
            warn!(
                "[OPPORTUNITY-JOURNAL] dropped_records={} reason={} chain_id={}",
                dropped, reason, self.chain_id
            );
        }
    }
}

fn recover_pending_dispatches_from<R: BufRead>(
    reader: R,
    chain_id: u64,
) -> io::Result<Vec<RecoveredDispatch>> {
    let mut pending = std::collections::HashMap::<String, RecoveredDispatch>::new();
    let mut malformed_rows = 0_u64;
    for line in reader.lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let row: JournalRecoveryRow = match serde_json::from_str(&line) {
            Ok(row) => row,
            Err(_) => {
                malformed_rows = malformed_rows.saturating_add(1);
                continue;
            }
        };
        if row.chain_id != chain_id {
            continue;
        }
        let Some(tx_hash) = row.tx_hash.map(|hash| hash.to_ascii_lowercase()) else {
            continue;
        };

        if row.stage == "dispatch" && row.outcome == "accepted" {
            if let Some(target_block) = row.target_block {
                pending.insert(
                    tx_hash.clone(),
                    RecoveredDispatch {
                        tx_hash,
                        opportunity_id: row.opportunity_id,
                        target_block,
                    },
                );
            }
        } else if row.stage == "receipt"
            && matches!(
                row.outcome.as_str(),
                "included_success" | "included_reverted" | "expired"
            )
        {
            pending.remove(&tx_hash);
        }
    }

    if malformed_rows > 0 {
        warn!(
            "[OPPORTUNITY-JOURNAL] ignored malformed recovery rows={} chain_id={}",
            malformed_rows, chain_id
        );
    }
    let mut recovered: Vec<_> = pending.into_values().collect();
    recovered.sort_by(|left, right| {
        left.target_block
            .cmp(&right.target_block)
            .then_with(|| left.tx_hash.cmp(&right.tx_hash))
    });
    Ok(recovered)
}

fn writer_loop(
    mut file: File,
    receiver: Receiver<JournalMessage>,
    chain_id: u64,
    dropped_records: Arc<AtomicU64>,
) {
    while let Ok(message) = receiver.recv() {
        let (event, acknowledgement) = match message {
            JournalMessage::Record(event) => (event, None),
            JournalMessage::Durable {
                event,
                acknowledgement,
            } => (event, Some(acknowledgement)),
        };
        let result = persist_record(&mut file, chain_id, &event);
        if let Some(acknowledgement) = acknowledgement {
            match result {
                Ok(()) => {
                    let _ = acknowledgement.send(Ok(()));
                }
                Err(error) => {
                    let dropped = dropped_records.fetch_add(1, Ordering::Relaxed) + 1;
                    error!(
                        "[OPPORTUNITY-JOURNAL] durable persistence failed chain_id={} dropped_records={} error={}",
                        chain_id, dropped, error
                    );
                    let _ = acknowledgement.send(Err(io::Error::new(
                        error.kind(),
                        error.to_string(),
                    )));
                }
            }
        } else if let Err(error) = result {
            let dropped = dropped_records.fetch_add(1, Ordering::Relaxed) + 1;
            error!(
                "[OPPORTUNITY-JOURNAL] persistence failed chain_id={} dropped_records={} error={}",
                chain_id, dropped, error
            );
        }
    }
    if let Err(error) = file.flush() {
        error!("[OPPORTUNITY-JOURNAL] final flush failed chain_id={} error={}", chain_id, error);
    }
}

fn persist_record(
    file: &mut File,
    chain_id: u64,
    event: &OpportunityJournalRecord,
) -> io::Result<()> {
    let persisted = PersistedRecord {
        schema_version: JOURNAL_SCHEMA_VERSION,
        timestamp: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
        chain_id,
        event,
    };
    serde_json::to_writer(&mut *file, &persisted)
        .map_err(io::Error::other)
        .and_then(|()| file.write_all(b"\n"))
        .and_then(|()| file.flush())
        .and_then(|()| file.sync_data())
}

#[cfg(test)]
mod recovery_tests {
    use super::{recover_pending_dispatches_from, RecoveredDispatch};
    use std::io::Cursor;

    fn row(
        chain_id: u64,
        stage: &str,
        outcome: &str,
        tx_hash: &str,
        opportunity_id: Option<&str>,
        target_block: Option<u64>,
    ) -> String {
        serde_json::json!({
            "chain_id": chain_id,
            "stage": stage,
            "outcome": outcome,
            "tx_hash": tx_hash,
            "opportunity_id": opportunity_id,
            "target_block": target_block,
        })
        .to_string()
    }

    #[test]
    fn recovery_folds_dispatches_and_closes_all_terminal_receipts() {
        let mut rows = Vec::new();
        for (tx_hash, outcome) in [
            ("0xA1", "included_success"),
            ("0xA2", "included_reverted"),
            ("0xA3", "expired"),
        ] {
            rows.push(row(
                1,
                "dispatch",
                "accepted",
                tx_hash,
                Some("0xopportunity"),
                Some(100),
            ));
            rows.push(row(1, "receipt", outcome, tx_hash, None, None));
        }
        rows.push(row(
            1,
            "dispatch",
            "accepted",
            "0xB1",
            Some("0xpending"),
            Some(101),
        ));
        rows.push(row(
            1,
            "dispatch",
            "accepted",
            "0xNO_TARGET",
            Some("0xignored"),
            None,
        ));
        rows.push(row(
            2,
            "dispatch",
            "accepted",
            "0xWRONG_CHAIN",
            Some("0xignored"),
            Some(100),
        ));
        rows.push("{truncated".to_string());
        rows.push(String::new());

        let recovered = recover_pending_dispatches_from(Cursor::new(rows.join("\n")), 1).unwrap();

        assert_eq!(
            recovered,
            vec![RecoveredDispatch {
                tx_hash: "0xb1".to_string(),
                opportunity_id: Some("0xpending".to_string()),
                target_block: 101,
            }]
        );
    }

    #[test]
    fn recovery_sort_is_deterministic_by_target_then_transaction_hash() {
        let rows = [
            row(1, "dispatch", "accepted", "0xB2", Some("0xb2"), Some(20)),
            row(1, "dispatch", "accepted", "0xC1", Some("0xc1"), Some(10)),
            row(1, "dispatch", "accepted", "0xA2", Some("0xa2"), Some(20)),
        ];

        let recovered = recover_pending_dispatches_from(Cursor::new(rows.join("\n")), 1).unwrap();

        assert_eq!(
            recovered,
            vec![
                RecoveredDispatch {
                    tx_hash: "0xc1".to_string(),
                    opportunity_id: Some("0xc1".to_string()),
                    target_block: 10,
                },
                RecoveredDispatch {
                    tx_hash: "0xa2".to_string(),
                    opportunity_id: Some("0xa2".to_string()),
                    target_block: 20,
                },
                RecoveredDispatch {
                    tx_hash: "0xb2".to_string(),
                    opportunity_id: Some("0xb2".to_string()),
                    target_block: 20,
                },
            ]
        );

        let reversed = rows.into_iter().rev().collect::<Vec<_>>();
        let recovered_reversed =
            recover_pending_dispatches_from(Cursor::new(reversed.join("\n")), 1).unwrap();
        assert_eq!(recovered_reversed, recovered);
    }
}
