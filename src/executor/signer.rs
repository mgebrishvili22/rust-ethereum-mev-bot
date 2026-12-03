use alloy::network::{EthereumWallet, TransactionBuilder};
use alloy::primitives::{Address, Bytes};
use alloy::rpc::types::TransactionRequest;
use alloy::signers::local::PrivateKeySigner;
use anyhow::{anyhow, Result};
use std::str::FromStr;

#[derive(Debug, Clone)]
pub struct LocalSigner {
    wallet: PrivateKeySigner,
    address: Address,
}

impl LocalSigner {
    pub fn new(private_key: &str) -> Result<Self> {
        let wallet = PrivateKeySigner::from_str(private_key)
            .map_err(|e| anyhow!("Failed to create wallet: {}", e))?;
        let address = wallet.address();
        Ok(Self { wallet, address })
    }

    pub fn address(&self) -> Address {
        self.address
    }

    /// The inner key signer — used to produce the Flashbots EIP-191 auth signature for
    /// MEV-Share bundle submission (`submit_mev_share_bundle`).
    pub fn private_key_signer(&self) -> &PrivateKeySigner {
        &self.wallet
    }

    pub async fn sign_transaction(&self, tx: TransactionRequest) -> Result<Bytes> {
        // Alloy's TransactionRequest can be built into a typed transaction and signed.
        // However, for raw RLP bytes, we often need to use the wallet to sign the hash 
        // or use a provider with a wallet.
        
        // Since we want raw bytes for `eth_sendBundle`, we need to sign and encode.
        // Alloy 0.7 approach:
        
        let wallet = EthereumWallet::from(self.wallet.clone());
        
        // We need to convert TransactionRequest to a buildable type or use the wallet directly.
        // A simpler way in Alloy is often to use the `Signer` trait on the wallet directly 
        // if we have the transaction struct (e.g. TxEip1559).
        
        // For now, let's assume we can use the wallet to sign the request if we convert it.
        // But `TransactionRequest` is a high-level RPC type.
        
        // Let's try to use the `build_unsigned` and then sign.
        // Or simpler: use the `sign_transaction` method if available on the wallet for the specific typed tx.
        
        // NOTE: Alloy's signing flow can be complex with generic networks.
        // We will construct a typed transaction from the request.
        
        let tx_envelope = tx.build(&wallet).await?;
        
        // Encode to RLP
        use alloy::eips::eip2718::Encodable2718;
        
        let encoded = tx_envelope.encoded_2718();
        Ok(Bytes::from(encoded))
    }
}
