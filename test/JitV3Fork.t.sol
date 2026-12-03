// SPDX-License-Identifier: MIT
pragma solidity ^0.8.20;

import "forge-std/Test.sol";
import "../contracts/MevBotOmniV2.sol";

interface IV3Pool {
    function slot0() external view returns (uint160 sqrtPriceX96, int24 tick, uint16, uint16, uint16, uint8, bool);
    function token0() external view returns (address);
    function token1() external view returns (address);
}

interface IERC20T2 {
    function balanceOf(address) external view returns (uint256);
    function allowance(address, address) external view returns (uint256);
}

/// Verifies the NEW V3 JIT (jitV3 mint→burn→collect) + ownerExec hatch on a mainnet fork,
/// BEFORE the (expensive, hopefully final) redeploy. Run:
///   forge test --fork-url https://your-rpc-endpoint.example --evm-version cancun --via-ir --match-contract JitV3Fork -vv
contract JitV3Fork is Test {
    receive() external payable {} // owner=this must accept the ETH/WETH sweep
    MevBotOmniV2 bot;
    address constant WETH = 0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2;
    address constant USDC = 0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48;
    // Uniswap V3 USDC/WETH 0.05% pool: token0=USDC, token1=WETH, fee=500, tickSpacing=10.
    address constant POOL = 0x88e6A0c2dDD26FEEb64F039a2c41296FcB3f5640;

    function setUp() public {
        bot = new MevBotOmniV2(
            address(this), address(this), WETH,
            0xBA12222222228d8Ba445958a75a0704d566BF2C8,
            0x87870Bca3F3fD6335C3F4ce8392D69350B4fA4E2,
            0x1F98431c8aD98523631AE4a59f267346ea31F984,
            0xe34f199b19b2b4f47f68442619d555527d244f78a3297ea89325f843f87b8b54,
            address(0), bytes32(0)
        );
    }

    function testJitV3MintBurnRoundTrip() public {
        (, int24 tick,,,,,) = IV3Pool(POOL).slot0();
        int24 spacing = 10;
        int24 base = (tick / spacing) * spacing;
        int24 tl = base - 20 * spacing;
        int24 tu = base + 20 * spacing;

        deal(WETH, address(bot), 100 ether);
        deal(USDC, address(bot), 1_000_000e6);

        uint256 wethBefore = IERC20T2(WETH).balanceOf(address(bot));
        uint128 L = 1e12;

        // MINT (+L): pool calls uniswapV3MintCallback to pull USDC + WETH owed.
        bot.jitV3(POOL, tl, tu, int128(L), 0, 0);
        uint256 wethAfterMint = IERC20T2(WETH).balanceOf(address(bot));
        assertLt(wethAfterMint, wethBefore, "mint should consume WETH");
        emit log_named_uint("WETH consumed by jitV3 mint", wethBefore - wethAfterMint);

        uint256 ownerWethBefore = IERC20T2(WETH).balanceOf(address(this));
        // BURN (-L): burn + collect principal (+ any fees); sweepAfterRun moves to owner.
        bot.jitV3(POOL, tl, tu, -int128(L), 0, 0);
        uint256 ownerWethAfter = IERC20T2(WETH).balanceOf(address(this));
        assertGt(ownerWethAfter, ownerWethBefore, "owner received no WETH from burn sweep");
        emit log_named_uint("owner WETH after jitV3 round-trip", ownerWethAfter);
        emit log_string("jitV3 mint->burn->collect round-trip OK");
    }

    function testOwnerExec() public {
        // Owner can drive ANY call through the contract — here, approve WETH to an address.
        address spender = address(0xBEEF);
        assertEq(IERC20T2(WETH).allowance(address(bot), spender), 0, "pre-approval not zero");
        bot.ownerExec(WETH, 0, abi.encodeWithSignature("approve(address,uint256)", spender, 12345));
        assertEq(IERC20T2(WETH).allowance(address(bot), spender), 12345, "ownerExec approve failed");
        emit log_string("ownerExec arbitrary call OK");
    }
}
