// SPDX-License-Identifier: MIT
pragma solidity ^0.8.20;

import "forge-std/Test.sol";
import "../contracts/MevBotOmniV2.sol";

interface IStateView {
    function getSlot0(bytes32 poolId) external view returns (uint160 sqrtPriceX96, int24 tick, uint24 protocolFee, uint24 lpFee);
}

interface IERC20T {
    function balanceOf(address) external view returns (uint256);
}

/// Verifies the new V4 JIT (jitV4 mint→burn) + multi-operator on a mainnet fork,
/// BEFORE any redeploy. Run:
///   forge test --fork-url https://your-rpc-endpoint.example --evm-version cancun --via-ir --match-contract JitV4Fork -vv
contract JitV4Fork is Test {
    receive() external payable {} // owner=this must accept the ETH sweep
    MevBotOmniV2 bot;
    address constant WETH = 0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2;
    address constant STATE_VIEW = 0x7fFE42C4a5DEeA5b0feC41C94C136Cf115597227;
    // Hookless WETH V4 pool found on-chain: currency0=0x024299…, currency1=WETH, fee=100, ts=1.
    address constant TOKEN0 = 0x024299c1D9ac7ba825BdBF80Dc4Ae01B94010881;

    function setUp() public {
        bot = new MevBotOmniV2(
            address(this),                                   // owner = test
            address(this),                                   // operator
            WETH,
            0xBA12222222228d8Ba445958a75a0704d566BF2C8,      // Balancer
            0x87870Bca3F3fD6335C3F4ce8392D69350B4fA4E2,      // Aave V3
            0x1F98431c8aD98523631AE4a59f267346ea31F984,      // Uni V3 factory
            0xe34f199b19b2b4f47f68442619d555527d244f78a3297ea89325f843f87b8b54,
            address(0), bytes32(0)
        );
    }

    function testMultiOperator() public {
        address w2 = address(0xBEEF);
        bot.addOperator(w2);
        assertTrue(bot.operators(w2), "operator not set");
        address[] memory ops = new address[](2);
        ops[0] = address(0xCAFE); ops[1] = address(0xD00D);
        bot.addOperators(ops);
        assertTrue(bot.operators(address(0xCAFE)) && bot.operators(address(0xD00D)), "batch operators failed");
    }

    function testJitMintBurnRoundTrip() public {
        V4PoolKey memory key = V4PoolKey({
            currency0: TOKEN0, currency1: WETH, fee: 100, tickSpacing: 1, hooks: address(0)
        });
        bytes32 poolId = keccak256(abi.encode(key));
        (, int24 tick,,) = IStateView(STATE_VIEW).getSlot0(poolId);

        int24 tl = tick - 50;
        int24 tu = tick + 50;

        // Fund the bot generously with both currencies.
        deal(WETH, address(bot), 100 ether);
        deal(TOKEN0, address(bot), 1e30);

        uint256 wethBefore = IERC20T(WETH).balanceOf(address(bot));
        uint256 t0Before = IERC20T(TOKEN0).balanceOf(address(bot));

        uint128 L = 1e15;

        // MINT: +L (settles token0+WETH in).
        bot.jitV4(key, tl, tu, int128(L), 0, 0);
        uint256 wethAfterMint = IERC20T(WETH).balanceOf(address(bot));
        assertLt(wethAfterMint, wethBefore, "mint should consume WETH");
        emit log_named_uint("WETH consumed by mint", wethBefore - wethAfterMint);

        uint256 ownerWethBefore = IERC20T(WETH).balanceOf(address(this));
        // BURN: -L (takes token0+WETH back; sweepAfterRun moves proceeds to owner=this).
        bot.jitV4(key, tl, tu, -int128(L), 0, 0);

        // After burn+sweep the OWNER holds ~all the bot's WETH (principal restored).
        uint256 ownerWethAfter = IERC20T(WETH).balanceOf(address(this));
        assertGt(ownerWethAfter, ownerWethBefore, "owner received no WETH from burn sweep");
        // Principal recovered with no loss (mint+burn round-trips; small +/- from the
        // position straddling current price is fine — we just must not lose principal).
        assertGe(ownerWethAfter, wethBefore - 1e15, "principal lost in JIT round-trip");
        emit log_named_uint("owner WETH after JIT round-trip", ownerWethAfter);
        emit log_string("JIT mint->burn round-trip OK");
    }
}
