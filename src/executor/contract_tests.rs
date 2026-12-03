#[cfg(test)]
mod integration_tests {
    use super::*;
    use crate::executor::{ExecutorService, MevBotContract};
    use alloy::primitives::{address, Address, U256, Bytes};
    
    #[tokio::test]
    async fn test_contract_encoding() {
        let contract_addr = address!("1111111111111111111111111111111111111111");
        let contract = MevBotContract::new(contract_addr);
        
        // Test execute() encoding
        let targets = vec![address!("2222222222222222222222222222222222222222")];
        let payloads = vec![Bytes::from(vec![0x12, 0x34, 0x56, 0x78])];
        let values = vec![U256::ZERO];
        
        let calldata = contract.encode_execute(targets, payloads, values);
        
        // Should have function selector (4 bytes) + ABI encoded params
        assert!(calldata.len() > 4, "Calldata too short");
        
        // First 4 bytes should be function selector
        let selector = &calldata[0..4];
        println!("Function selector: 0x{}", hex::encode(selector));
    }
    
    #[tokio::test]
    async fn test_flash_loan_encoding() {
        let contract_addr = address!("1111111111111111111111111111111111111111");
        let contract = MevBotContract::new(contract_addr);
        
        let weth = address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");
        let tokens = vec![weth];
        let amounts = vec![U256::from(1_000_000_000_000_000_000u64)]; // 1 WETH
        let user_data = Bytes::from(vec![0xaa, 0xbb, 0xcc]);
        
        let calldata = contract.encode_flash_loan(tokens, amounts, user_data);
        
        assert!(calldata.len() > 4);
        println!("Flash loan calldata length: {} bytes", calldata.len());
    }
    
    #[test]
    fn test_withdraw_encoding() {
        let contract_addr = address!("1111111111111111111111111111111111111111");
        let contract = MevBotContract::new(contract_addr);
        
        let calldata = contract.encode_withdraw_eth();
        
        // withdrawETH() has no params, so should be just 4 bytes (selector)
        assert_eq!(calldata.len(), 4);
        println!("Withdraw ETH selector: 0x{}", hex::encode(&calldata));
    }
}
