use alloy::primitives::Address;
use alloy::providers::{Provider, ProviderBuilder};
use anyhow::Result;
use std::str::FromStr;

#[tokio::main]
async fn main() -> Result<()> {
    println!("\n🔍 MEV Bot Configuration Validator\n");
    println!("======================================");
    
    // Load .env
    dotenv::dotenv().ok();
    
    let mut errors = Vec::new();
    let mut warnings = Vec::new();
    
    // 1. Check RPC endpoints
    println!("\n1️⃣  Checking RPC Endpoints...");
    let http_url = match std::env::var("NETHERMIND_HTTP") {
        Ok(url) => {
            println!("   ✅ HTTP RPC: {}", url);
            
            // Test connection
            match ProviderBuilder::new().connect_http(url.parse().unwrap()).get_block_number().await {
                Ok(block) => {
                    println!("   ✅ Connected! Current block: {}", block);
                }
                Err(e) => {
                    errors.push(format!("Failed to connect to HTTP RPC: {}", e));
                }
            }
            url
        }
        Err(_) => {
            errors.push("NETHERMIND_HTTP not set in .env".to_string());
            String::new()
        }
    };
    
    match std::env::var("NETHERMIND_WS") {
        Ok(url) => println!("   ✅ WebSocket RPC: {}", url),
        Err(_) => warnings.push("NETHERMIND_WS not set - real-time streaming disabled".to_string()),
    }
    
    // 2. Check Private Key
    println!("\n2️⃣  Checking Wallet Configuration...");
    let _private_key = match std::env::var("PRIVATE_KEY") {
        Ok(key) => {
            if key.starts_with("0x00000000") || key.len() < 64 {
                errors.push("PRIVATE_KEY appears to be example/placeholder - use real key!".to_string());
            } else {
                println!("   ✅ Private key loaded (length: {} chars)", key.len());
            }
            key
        }
        Err(_) => {
            errors.push("PRIVATE_KEY not set in .env".to_string());
            String::new()
        }
    };
    
    // Check executor address balance
    if !http_url.is_empty() {
        match std::env::var("EXECUTOR_ADDRESS") {
            Ok(addr) => match Address::from_str(&addr) {
                Ok(executor_addr) => {
                    match ProviderBuilder::new()
                        .connect_http(http_url.parse().unwrap())
                        .get_balance(executor_addr)
                        .await
                    {
                        Ok(balance) => {
                            let balance_eth = balance.to::<u128>() as f64 / 1e18;
                            println!("   ✅ Executor address: {}", addr);
                            println!("   ✅ Executor balance: {:.6} ETH", balance_eth);

                            if balance_eth < 0.01 {
                                warnings.push(format!(
                                    "Executor balance is low ({:.6} ETH) - gas runway may be too small",
                                    balance_eth
                                ));
                            }

                            if let Ok(max_loss) = std::env::var("LIVE_MAX_LOSS_PER_BLOCK_ETH")
                                .ok()
                                .and_then(|v| v.parse::<f64>().ok())
                                .ok_or(())
                            {
                                if max_loss > balance_eth {
                                    warnings.push(format!(
                                        "LIVE_MAX_LOSS_PER_BLOCK_ETH ({:.6}) exceeds executor balance ({:.6} ETH)",
                                        max_loss, balance_eth
                                    ));
                                }
                            }
                        }
                        Err(e) => {
                            warnings.push(format!("Could not fetch executor balance: {}", e));
                        }
                    }
                }
                Err(_) => {
                    errors.push(format!("EXECUTOR_ADDRESS '{}' is not a valid Ethereum address", addr));
                }
            },
            Err(_) => {
                errors.push("EXECUTOR_ADDRESS not set in .env".to_string());
            }
        }
    }
    
    // 3. Check Contract Address
    println!("\n3️⃣  Checking Contract Configuration...");
    let _contract_addr = match std::env::var("CONTRACT_ADDRESS") {
        Ok(addr) => {
            if addr == "YOUR_BUNDLE_SIGNER_KEY" {
                errors.push("CONTRACT_ADDRESS is zero address - deploy contract first!".to_string());
                errors.push("Run: forge script script/DeployUltra.s.sol --broadcast".to_string());
            } else {
                println!("   ✅ Contract address: {}", addr);
                
                // Validate it's a valid address
                match Address::from_str(&addr) {
                    Ok(_) => {
                        // Check if contract is deployed on-chain
                        if !http_url.is_empty() {
                            match ProviderBuilder::new().connect_http(http_url.parse().unwrap())
                                .get_code_at(Address::from_str(&addr).unwrap()).await {
                                Ok(code) => {
                                    if code.is_empty() {
                                        errors.push(format!("Contract {} has no code - not deployed!", addr));
                                    } else {
                                        println!("   ✅ Contract is deployed on-chain (code size: {} bytes)", code.len());
                                    }
                                }
                                Err(e) => {
                                    warnings.push(format!("Could not verify contract deployment: {}", e));
                                }
                            }
                        }
                    }
                    Err(_) => {
                        errors.push(format!("CONTRACT_ADDRESS '{}' is not a valid Ethereum address", addr));
                    }
                }
            }
            addr
        }
        Err(_) => {
            errors.push("CONTRACT_ADDRESS not set in .env".to_string());
            String::new()
        }
    };
    
    // 4. Check DRY_RUN mode
    println!("\n4️⃣  Checking Safety Settings...");
    let dry_run = std::env::var("DRY_RUN")
        .ok()
        .map(|v| v.eq_ignore_ascii_case("true") || v == "1")
        .unwrap_or(true);
    let paper_execution = std::env::var("PAPER_EXECUTION")
        .ok()
        .map(|v| v.eq_ignore_ascii_case("true") || v == "1")
        .unwrap_or(false);
    let auto_live_when_ready = std::env::var("ENABLE_REAL_SUBMISSION_IF_READY")
        .ok()
        .map(|v| v.eq_ignore_ascii_case("true") || v == "1")
        .unwrap_or(false);
    let confirm_live = std::env::var("CONFIRM_LIVE_TRADING")
        .ok()
        .map(|v| v.eq_ignore_ascii_case("true") || v == "1")
        .unwrap_or(false);

    if dry_run {
        println!("   ✅ DRY_RUN=true - Safe mode (no real transactions)");
    } else if paper_execution && auto_live_when_ready {
        println!("   ⚠️  DRY_RUN=false + PAPER_EXECUTION=true - paper-until-ready live transition mode");
        println!("   ⚠️  Real submission starts only after readiness gate passes");
    } else if paper_execution {
        println!("   ⚠️  DRY_RUN=false + PAPER_EXECUTION=true - live process, but submissions stay disabled");
        warnings.push("PAPER_EXECUTION=true will keep submissions disabled".to_string());
    } else {
        println!("   ⚠️  DRY_RUN=false - LIVE submission mode");
        warnings.push("Live mode enabled - ensure you understand the risks!".to_string());
    }

    if !dry_run && !confirm_live {
        errors.push("CONFIRM_LIVE_TRADING must be true when DRY_RUN=false".to_string());
    }
    
    // 5. Check Bundle Signer Key
    println!("\n5️⃣  Checking Flashbots Configuration...");
    match std::env::var("BUNDLE_SIGNER_KEY") {
        Ok(key) => {
            if key.starts_with("0x00000000") || key.len() < 64 {
                warnings.push("BUNDLE_SIGNER_KEY appears to be placeholder".to_string());
            } else {
                println!("   ✅ Bundle signer key loaded");
            }
        }
        Err(_) => {
            warnings.push("BUNDLE_SIGNER_KEY not set - Flashbots bundles may fail".to_string());
        }
    }
    
    // Summary
    println!("\n======================================");
    println!("📊 VALIDATION SUMMARY\n");
    
    if errors.is_empty() && warnings.is_empty() {
        println!("✅ All checks passed! Configuration is ready.");
        println!("\nYou can now run the bot:");
        println!("  cargo run --release");
    } else {
        if !errors.is_empty() {
            println!("❌ ERRORS ({}):", errors.len());
            for (i, err) in errors.iter().enumerate() {
                println!("   {}. {}", i + 1, err);
            }
        }
        
        if !warnings.is_empty() {
            println!("\n⚠️  WARNINGS ({}):", warnings.len());
            for (i, warn) in warnings.iter().enumerate() {
                println!("   {}. {}", i + 1, warn);
            }
        }
        
        if !errors.is_empty() {
            println!("\n❌ Configuration has critical errors - fix them before running bot!");
            std::process::exit(1);
        } else {
            println!("\n✅ Configuration is valid but has warnings - review them before proceeding.");
        }
    }
    
    println!("======================================\n");
    
    Ok(())
}
