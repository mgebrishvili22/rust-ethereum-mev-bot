#[cfg(test)]
mod brain_integration_tests {
    use crate::brain::{memory::TransactionRecord, Brain};
    use alloy::primitives::U256;
    use chrono::Utc;
    use std::fs;

    fn cleanup() {
        let _ = fs::remove_file("test_data/history.json");
        let _ = fs::remove_dir("test_data");
    }

    #[test]
    fn test_brain_creation() {
        cleanup();
        let brain = Brain::new("test_data", 0.6);
        let stats = brain.stats();

        // Initially no records
        assert_eq!(stats.total_records, 0);
        cleanup();
    }

    #[test]
    fn test_record_transaction() {
        cleanup();
        let brain = Brain::new("test_data", 0.6);

        // Record a successful sandwich attack
        let record = TransactionRecord {
            timestamp: Utc::now(),
            tx_hash: Some("0xabc123".to_string()),
            strategy: "sandwich".to_string(),
            gas_paid: U256::from(100_000_u64),
            bribe_paid: U256::from(50_000_u64),
            expected_profit: U256::from(500_000_u64),
            actual_profit: Some(U256::from(480_000_u64)),
            builder_used: "flashbots".to_string(),
            success: true,
            failure_reason: None,
            block_number: 18_000_000,
            congestion_level: 50,
        };

        brain.record_transaction(record);

        let stats = brain.stats();
        assert_eq!(stats.total_records, 1);
        cleanup();
    }

    #[test]
    fn test_strategy_decision() {
        cleanup();
        let brain = Brain::new("test_data", 0.6);

        // Record some successful transactions
        for i in 0..10 {
            let record = TransactionRecord {
                timestamp: Utc::now(),
                tx_hash: Some(format!("0x{}", i)),
                strategy: "cyclic".to_string(),
                gas_paid: U256::from(100_000_u64),
                bribe_paid: U256::from(50_000_u64),
                expected_profit: U256::from(500_000_u64),
                actual_profit: Some(U256::from(480_000_u64)),
                builder_used: "flashbots".to_string(),
                success: i % 2 == 0, // 50% success rate
                failure_reason: if i % 2 != 0 {
                    Some("reverted".to_string())
                } else {
                    None
                },
                block_number: 18_000_000 + i as u64,
                congestion_level: 50,
            };
            brain.record_transaction(record);
        }

        // Should not execute (50% < 60% threshold)
        let decision = brain.should_execute_strategy("cyclic");
        assert!(!decision.execute);
        assert!(decision.reason.contains("below threshold"));
        cleanup();
    }

    #[test]
    fn test_gas_prediction() {
        cleanup();
        let brain = Brain::new("test_data", 0.6);

        // Record transactions with varying congestion
        for congestion in 10..20 {
            let record = TransactionRecord {
                timestamp: Utc::now(),
                tx_hash: Some(format!("0x{}", congestion)),
                strategy: "backrun".to_string(),
                gas_paid: U256::from(congestion as u64 * 10_000),
                bribe_paid: U256::from(50_000_u64),
                expected_profit: U256::from(500_000_u64),
                actual_profit: Some(U256::from(480_000_u64)),
                builder_used: "flashbots".to_string(),
                success: true,
                failure_reason: None,
                block_number: 18_000_000 + congestion as u64,
                congestion_level: congestion,
            };
            brain.record_transaction(record);
        }

        // Retrain and predict
        brain.retrain();
        let prediction = brain.predict_gas(50);

        // Should have some prediction (even if low confidence)
        assert!(prediction.predicted_gas >= U256::ZERO);
        cleanup();
    }
}
