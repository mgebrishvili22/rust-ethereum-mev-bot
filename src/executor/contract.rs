use alloy::primitives::{Address, U256, Bytes};
use alloy::sol;
use alloy::sol_types::SolCall;

// Generate Rust bindings for our MevBot.sol contract
sol! {
    #[sol(rpc)]
    contract MevBot {
        // Execute atomic arbitrage
        function execute(
            address[] calldata targets,
            bytes[] calldata payloads,
            uint256[] calldata values
        ) external payable;
        
        // Request flash loan from Balancer
        function requestFlashLoan(
            address[] calldata tokens,
            uint256[] calldata amounts,
            bytes calldata userData
        ) external;
        
        // Withdraw profits
        function withdrawETH() external;
        function withdrawToken(address token) external;
        
        // Approve tokens for trading
        function approveToken(address token, address spender, uint256 amount) external;
    }
}

/// Contract call encoder for MevBot.sol
#[allow(dead_code)]
pub struct MevBotContract {
    pub address: Address,
}

#[allow(dead_code)]
impl MevBotContract {
    pub fn new(address: Address) -> Self {
        Self { address }
    }
    
    /// Encode execute() call for atomic arbitrage
    /// This is the main function that strategies will use
    pub fn encode_execute(
        &self,
        targets: Vec<Address>,
        payloads: Vec<Bytes>,
        values: Vec<U256>,
    ) -> Bytes {
        let call = MevBot::executeCall {
            targets,
            payloads,
            values,
        };
        
        Bytes::from(call.abi_encode())
    }
    
    /// Encode requestFlashLoan() call
    /// Used for strategies that need flash loans
    pub fn encode_flash_loan(
        &self,
        tokens: Vec<Address>,
        amounts: Vec<U256>,
        user_data: Bytes,
    ) -> Bytes {
        let call = MevBot::requestFlashLoanCall {
            tokens,
            amounts,
            userData: user_data,
        };
        
        Bytes::from(call.abi_encode())
    }
    
    /// Encode withdrawETH() call
    pub fn encode_withdraw_eth(&self) -> Bytes {
        let call = MevBot::withdrawETHCall {};
        Bytes::from(call.abi_encode())
    }
    
    /// Encode withdrawToken() call
    pub fn encode_withdraw_token(&self, token: Address) -> Bytes {
        let call = MevBot::withdrawTokenCall { token };
        Bytes::from(call.abi_encode())
    }
    
    /// Encode approveToken() call
    pub fn encode_approve_token(&self, token: Address, spender: Address, amount: U256) -> Bytes {
        let call = MevBot::approveTokenCall {
            token,
            spender,
            amount,
        };
        Bytes::from(call.abi_encode())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::address;
    
    #[test]
    fn test_encode_execute() {
        let contract = MevBotContract::new(address!("0000000000000000000000000000000000000001"));
        
        let targets = vec![address!("0000000000000000000000000000000000000002")];
        let payloads = vec![Bytes::from(vec![0x12, 0x34])];
        let values = vec![U256::ZERO];
        
        let encoded = contract.encode_execute(targets, payloads, values);
        
        // Should start with function selector
        assert!(encoded.len() > 4);
    }
}
