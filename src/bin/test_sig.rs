use alloy::signers::{local::PrivateKeySigner, Signer};
use alloy::primitives::keccak256;

#[tokio::main]
async fn main() {
    let key = "c2212cb73b2860575a956fdbb6e8f6ec912cbb35d88a5063370934b023b2a819";
    let signer: PrivateKeySigner = key.parse().unwrap();
    println!("Address: 0x{:x}", signer.address());
    
    let body = r#"{"jsonrpc":"2.0","method":"mev_sendBundle","params":[{"test":1}],"id":1}"#;
    let body_hash = keccak256(body.as_bytes());
    let sig = signer.sign_message(body_hash.as_slice()).await.unwrap();
    let sig_bytes = sig.as_bytes();
    println!("V byte (raw): {}", sig_bytes[64]);
    println!("V byte + 27: {}", sig_bytes[64] + 27);
    println!("Sig hex (raw): {}", hex::encode(sig_bytes));
    let mut fixed = sig_bytes.clone();
    fixed[64] += 27;
    println!("Sig hex (+27): {}", hex::encode(fixed));
}
