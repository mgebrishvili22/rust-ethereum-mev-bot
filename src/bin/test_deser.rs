use alloy::primitives::Address;
use serde::{Deserialize, Serialize};

#[derive(Debug, Deserialize, Serialize)]
struct TestPool {
    address: Address,
    token0: Address,
    token1: Address,
}

fn main() {
    let json = r#"{"address":"0x00031554ee74e4a6d497677e5152d94c3dbe5f46","token0":"0x59c8c614bcf74041143710ec09e5837d9383ba16","token1":"0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2"}"#;
    match serde_json::from_str::<TestPool>(json) {
        Ok(p) => println!(" Parsed: {:?}", p.address),
        Err(e) => println!(" Failed: {}", e),
    }
}
