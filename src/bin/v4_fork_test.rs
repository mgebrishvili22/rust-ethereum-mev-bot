//! Targeted fork test for the Universal Router V4 swap encoder.
//!
//! Forks mainnet at the latest block (via the local RPC), deals WETH to a test
//! EOA, then runs the EXACT two-step sequence our bot emits for a V4 hop:
//!   1. WETH.transfer(UniversalRouter, amountIn)
//!   2. UniversalRouter.execute(V4_SWAP: SWAP_EXACT_IN_SINGLE + SETTLE_ALL + TAKE_ALL)
//! and asserts the output token landed in the EOA. This proves `encode_ur_v4_exact_in_single`
//! produces calldata the live Universal Router accepts and executes.
//!
//! Run: cargo run --release --bin v4_fork_test

use std::sync::Arc;

use alloy::primitives::{address, keccak256, Address, U256};
use alloy::primitives::aliases::U24;
use alloy::providers::ProviderBuilder;
use revm::context::TxEnv;
use revm::context_interface::result::ExecutionResult;
use revm::database::CacheDB;
use revm::primitives::{hardfork::SpecId, Bytes as RevmBytes, TxKind, U256 as RevmU256};
use revm::state::AccountInfo;
use revm::{Context, ExecuteCommitEvm, MainBuilder};

use rust_ethereum_mev_bot::executor::encoder::SwapEncoder;
use rust_ethereum_mev_bot::simulator::fork_db::ForkDB;

const WETH: Address = address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");
const UR: Address = address!("66a9893cC07D91D95644AEDD05D03f95e1dBA8Af");

// Hookless WETH V4 pool found on-chain (currency1 = WETH, fee=100, tickSpacing=1).
const POOL_C0: Address = address!("024299c1d9ac7ba825bdbf80dc4ae01b94010881");
const POOL_FEE: u32 = 100;
const POOL_TICK_SPACING: i32 = 1;

fn weth_balance_slot(holder: Address) -> U256 {
    // WETH9 balanceOf mapping is at storage slot 3: keccak256(pad32(holder) ++ pad32(3)).
    let mut buf = [0u8; 64];
    buf[12..32].copy_from_slice(holder.as_slice());
    buf[63] = 3;
    U256::from_be_bytes::<32>(keccak256(&buf).into())
}

fn rv(u: U256) -> RevmU256 {
    RevmU256::from_be_bytes::<32>(u.to_be_bytes::<32>())
}

fn main() -> anyhow::Result<()> {
    let rpc = std::env::var("NETHERMIND_HTTP").unwrap_or_else(|_| "https://your-rpc-endpoint.example".into());
    let provider = Arc::new(
        ProviderBuilder::new()
            .disable_recommended_fillers()
            .connect_http(rpc.parse()?),
    );

    // Latest block number (sync).
    let block: u64 = {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
        rt.block_on(async {
            use alloy::providers::Provider;
            provider.get_block_number().await
        })?
    };
    println!("[FORK-TEST] forking at block {}", block);

    let fork_db = ForkDB::new(provider.clone(), Some(block));
    let mut cache_db = CacheDB::new(fork_db);

    let eoa: Address = address!("00000000000000000000000000000000DeaDBeef");
    let amount_in = U256::from(10_000_000_000_000_000u128); // 0.01 WETH

    // Fund the EOA with ETH (gas) and WETH (input).
    cache_db.insert_account_info(
        eoa,
        AccountInfo { balance: RevmU256::from(100u128) * RevmU256::from(10u128).pow(RevmU256::from(18u128)), ..Default::default() },
    );
    cache_db
        .insert_account_storage(WETH, rv(weth_balance_slot(eoa)), rv(amount_in))
        .map_err(|e| anyhow::anyhow!("deal WETH failed: {}", e))?;

    let mut context: Context<
        revm::context::BlockEnv,
        TxEnv,
        revm::context::CfgEnv,
        CacheDB<ForkDB>,
    > = Context::new(cache_db, SpecId::CANCUN);
    context.cfg.disable_base_fee = true;
    context.cfg.disable_eip3607 = true;
    context.cfg.disable_nonce_check = true;
    context.block.number = RevmU256::from(block);
    context.block.timestamp = RevmU256::from(1_900_000_000u64);
    let mut evm = context.build_mainnet();

    // --- Step 1: WETH.transfer(UR, amountIn) ---
    {
        let transfer = SwapEncoder::encode_erc20_transfer(UR, amount_in);
        let mut tx = TxEnv::default();
        tx.caller = eoa;
        tx.kind = TxKind::Call(WETH);
        tx.data = RevmBytes::from(transfer.to_vec());
        tx.gas_limit = 200_000;
        tx.gas_price = 0;
        tx.nonce = 0;
        match evm.transact_commit(tx) {
            Ok(ExecutionResult::Success { .. }) => println!("[FORK-TEST] step1 WETH.transfer -> UR: OK"),
            other => {
                println!("[FORK-TEST] step1 FAILED: {:?}", other);
                return Ok(());
            }
        }
    }

    // --- Step 2: UR.execute(V4_SWAP) WETH -> POOL_C0 ---
    let zero_for_one = POOL_C0 == WETH; // WETH is currency1 here -> false (1 -> 0)
    let swap_cd = SwapEncoder::encode_ur_v4_exact_in_single(
        POOL_C0,            // currency0
        WETH,               // currency1
        U24::from(POOL_FEE),
        POOL_TICK_SPACING,
        Address::ZERO,      // hookless
        zero_for_one,
        amount_in.try_into().unwrap(),
        0u128,              // min out = 0 for the test
        WETH,               // currency_in
        POOL_C0,            // currency_out
        U256::MAX,          // deadline
    );
    {
        let mut tx = TxEnv::default();
        tx.caller = eoa;
        tx.kind = TxKind::Call(UR);
        tx.data = RevmBytes::from(swap_cd.to_vec());
        tx.gas_limit = 3_000_000;
        tx.gas_price = 0;
        tx.nonce = 1;
        match evm.transact_commit(tx) {
            Ok(ExecutionResult::Success { gas_used, .. }) => {
                println!("[FORK-TEST] step2 UR.execute(V4_SWAP): OK gas_used={}", gas_used)
            }
            Ok(ExecutionResult::Revert { output, gas_used }) => {
                println!("[FORK-TEST] step2 REVERTED gas={} output=0x{}", gas_used, hex::encode(&output));
                return Ok(());
            }
            other => {
                println!("[FORK-TEST] step2 HALT/ERR: {:?}", other);
                return Ok(());
            }
        }
    }

    // --- Step 3: read POOL_C0.balanceOf(eoa) ---
    {
        let mut data = vec![0x70u8, 0xa0, 0x82, 0x31];
        data.extend_from_slice(&[0u8; 12]);
        data.extend_from_slice(eoa.as_slice());
        let mut tx = TxEnv::default();
        tx.caller = eoa;
        tx.kind = TxKind::Call(POOL_C0);
        tx.data = RevmBytes::from(data);
        tx.gas_limit = 200_000;
        tx.gas_price = 0;
        tx.nonce = 2;
        match evm.transact_commit(tx) {
            Ok(ExecutionResult::Success { output, .. }) => {
                    let bal = U256::from_be_slice(output.data());
                    if bal > U256::ZERO {
                        println!("[FORK-TEST] ✅ SUCCESS — EOA received {} units of output token 0x{}", bal, hex::encode(POOL_C0));
                        println!("[FORK-TEST] Universal Router V4 encoder VERIFIED end-to-end.");
                    } else {
                        println!("[FORK-TEST] ⚠️ swap returned but output balance is 0 (unexpected)");
                    }
            }
            Ok(other) => println!("[FORK-TEST] balanceOf read failed: {:?}", other),
            Err(e) => println!("[FORK-TEST] balanceOf transact err: {:?}", e),
        }
    }

    Ok(())
}
