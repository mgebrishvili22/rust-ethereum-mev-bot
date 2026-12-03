use alloy::primitives::{Address, Bytes, U256};
use alloy::rpc::types::TransactionRequest;
use alloy::providers::{Provider, RootProvider};
use alloy::transports::http::{Client, Http};
use anyhow::{bail, ensure, Result};
use std::sync::Arc;
use crate::executor::nonce::NonceManager;

pub struct TxBuilder {
    provider: Arc<RootProvider>,
    nonce_manager: Arc<NonceManager>,
    chain_id: u64,
}

impl TxBuilder {
    pub fn new(
        provider: Arc<RootProvider>,
        nonce_manager: Arc<NonceManager>,
        chain_id: u64,
    ) -> Self {
        Self {
            provider,
            nonce_manager,
            chain_id,
        }
    }

    pub async fn build_arbitrage_tx(
        &self,
        to: Address,
        data: Bytes,
        gas_limit: u64,
        max_fee_per_gas: u128,
        max_priority_fee_per_gas: u128,
        sender: Address,
        force_nonce: Option<u64>,
    ) -> Result<TransactionRequest> {
        // 1. Get Nonce - use forced nonce if provided, otherwise fetch fresh
        let nonce = match force_nonce {
            Some(n) => n,
            None => self.nonce_manager.get_next_nonce(sender).await?,
        };

        // 2. Build initial tx for access list generation
        let mut tx = TransactionRequest::default()
            .from(sender)
            .to(to)
            .input(data.clone().into())
            .value(U256::ZERO) // Usually 0 for arb, unless wrapping ETH
            .nonce(nonce)
            .gas_limit(gas_limit)
            .max_fee_per_gas(max_fee_per_gas)
            .max_priority_fee_per_gas(max_priority_fee_per_gas);
            
        tx.chain_id = Some(self.chain_id);

        // Reject a request whose full EIP-1559/legacy gas envelope cannot be
        // funded. Priority-fee budgeting alone does not bound maxFeePerGas.
        self.ensure_affordable(&tx).await?;

        // 3. Generate Access List (Optional but recommended for gas savings)
        // Note: alloy provider might not have direct create_access_list helper on RootProvider easily accessible 
        // without specific trait imports or it might be expensive. 
        // For high-speed arb, we might skip or use a pre-computed list if targets are known.
        // Let's try to fetch it if possible, otherwise empty.
        
        match self.provider.create_access_list(&tx).await {
            Ok(al_resp) => {
                tx = tx.access_list(al_resp.access_list);
            },
            Err(_e) => {
                // tracing::warn!("Failed to create access list: {}", e);
                // Continue without access list
            }
        }

        Ok(tx)
    }

    pub async fn build_tx_with_nonce(
        &self,
        to: Address,
        data: Bytes,
        gas_limit: u64,
        max_fee_per_gas: u128,
        max_priority_fee_per_gas: u128,
        sender: Address,
        nonce: u64,
    ) -> Result<TransactionRequest> {
        let mut tx = TransactionRequest::default()
            .from(sender)
            .to(to)
            .input(data.into())
            .value(U256::ZERO)
            .nonce(nonce)
            .gas_limit(gas_limit)
            .max_fee_per_gas(max_fee_per_gas)
            .max_priority_fee_per_gas(max_priority_fee_per_gas);
            
        tx.chain_id = Some(self.chain_id);
        self.ensure_affordable(&tx).await?;
        Ok(tx)
    }

    pub async fn build_sweetener_tx(
        &self,
        sender: Address,
        max_fee_per_gas: u128,
        max_priority_fee_per_gas: u128,
        nonce: u64,
        tip_wei: U256,
    ) -> Result<TransactionRequest> {
        // Sweetener: send small ETH tip to a burn address
        // The builder gets the priority fee + the value. 
        const BURN_ADDRESS: Address = alloy::primitives::address!("000000000000000000000000000000000000dEaD");
        
        let mut tx = TransactionRequest::default()
            .from(sender)
            .to(BURN_ADDRESS)
            .value(tip_wei)
            .nonce(nonce)
            .gas_limit(21_000)
            .max_fee_per_gas(max_fee_per_gas)
            .max_priority_fee_per_gas(max_priority_fee_per_gas);
            
        tx.chain_id = Some(self.chain_id);
        self.ensure_affordable(&tx).await?;
        Ok(tx)
    }

    async fn ensure_affordable(&self, tx: &TransactionRequest) -> Result<()> {
        let sender = tx
            .from
            .ok_or_else(|| anyhow::anyhow!("final transaction sender is missing"))?;
        let gas_limit = tx
            .gas
            .ok_or_else(|| anyhow::anyhow!("final transaction gas limit is missing"))?;
        ensure!(gas_limit > 0, "final transaction gas limit is zero");

        let fee_cap = match (tx.max_fee_per_gas, tx.gas_price) {
            (Some(_), Some(_)) => bail!("final transaction has both EIP-1559 and legacy fee caps"),
            (Some(max_fee), None) => {
                if let Some(priority_fee) = tx.max_priority_fee_per_gas {
                    ensure!(
                        priority_fee <= max_fee,
                        "final transaction priority fee exceeds max fee"
                    );
                }
                max_fee
            }
            (None, Some(gas_price)) => {
                ensure!(
                    tx.max_priority_fee_per_gas.is_none(),
                    "legacy transaction has an EIP-1559 priority fee"
                );
                gas_price
            }
            (None, None) => bail!("final transaction fee cap is missing"),
        };
        ensure!(fee_cap > 0, "final transaction fee cap is zero");
        let gas_envelope = alloy::primitives::U256::from(gas_limit)
            .checked_mul(alloy::primitives::U256::from(fee_cap))
            .ok_or_else(|| anyhow::anyhow!("final transaction gas envelope overflows"))?;
        let required = gas_envelope
            .checked_add(tx.value.unwrap_or_default())
            .ok_or_else(|| anyhow::anyhow!("final transaction gas and value envelope overflows"))?;
        let balance = self
            .provider
            .get_balance(sender)
            .block_id(alloy::rpc::types::BlockNumberOrTag::Pending.into())
            .await
            .map_err(|_| anyhow::anyhow!("pending sender balance unavailable for affordability check"))?;
        if balance < required {
            let deficit = required - balance;
            tracing::warn!(
                "[TX-AFFORDABILITY] stage=final_request result=insufficient from={} balance_wei={} required_wei={} deficit_wei={} value_wei={} gas_limit={} fee_cap_wei={} gas_reserve_wei={}",
                sender,
                balance,
                required,
                deficit,
                tx.value.unwrap_or_default(),
                gas_limit,
                fee_cap,
                gas_envelope,
            );
            bail!(
                "pending balance cannot cover final transaction envelope: balance_wei={} required_wei={} deficit_wei={} value_wei={} gas_limit={} fee_cap_wei={}",
                balance,
                required,
                deficit,
                tx.value.unwrap_or_default(),
                gas_limit,
                fee_cap,
            );
        }
        tracing::info!(
            "[TX-AFFORDABILITY] stage=final_request result=pass from={} balance_wei={} required_wei={} remaining_wei={} value_wei={} gas_limit={} fee_cap_wei={} gas_reserve_wei={}",
            sender,
            balance,
            required,
            balance - required,
            tx.value.unwrap_or_default(),
            gas_limit,
            fee_cap,
            gas_envelope,
        );
        Ok(())
    }
}
