// SPDX-License-Identifier: MIT
pragma solidity ^0.8.20;

import "forge-std/Test.sol";
import "../contracts/MevBotFortressUniV3Frozen.sol";

interface IERC20FrozenRead {
    function balanceOf(address account) external view returns (uint256);
}

contract FrozenLiveCandidateTest is Test {
    receive() external payable {}

    struct Metrics {
        uint256 swapSuccessCount;
        uint256 swapRevertCount;
        uint256 callbackMismatchCount;
        uint256 slippageRevertCount;
        uint256 residualBalanceViolations;
        uint256 nonIdleEndCount;
    }

    address internal constant USDC = 0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48;
    address internal constant WETH = 0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2;
    address internal constant UNISWAP_V3_FACTORY = 0x1F98431c8aD98523631AE4a59f267346ea31F984;
    bytes32 internal constant UNISWAP_V3_INIT_CODE_HASH = 0xe34f199b19b2b4f47f68442619d555527d244f78a3297ea89325f843f87b8b54;

    uint24 internal constant FEE_TIER = 500;

    MevBotFortressUniV3Frozen internal frozen;

    function setUp() public {
        vm.createSelectFork(vm.rpcUrl("mainnet"));

        frozen = new MevBotFortressUniV3Frozen(
            UNISWAP_V3_FACTORY,
            UNISWAP_V3_INIT_CODE_HASH,
            USDC,
            WETH,
            FEE_TIER,
            3,
            2,
            350_000
        );

        assertEq(frozen.FACTORY(), UNISWAP_V3_FACTORY);
        assertEq(frozen.INIT_CODE_HASH(), UNISWAP_V3_INIT_CODE_HASH);
        assertEq(frozen.TOKEN_IN(), USDC);
        assertEq(frozen.TOKEN_OUT(), WETH);
        assertEq(frozen.FEE_TIER(), FEE_TIER);
        assertGt(frozen.COMPUTED_POOL().code.length, 0);
    }

    function test_frozen_phase3_real_swap_100plus() public {
        Metrics memory m;
        uint256 iterations = 120;

        for (uint256 i = 0; i < iterations; ++i) {
            uint256 seed = uint256(keccak256(abi.encodePacked("FROZEN_P3", i)));
            uint256 amountIn = 1_000_000 + (seed % 4_000_000);
            uint256 minOut = ((seed & 0x7) == 0) ? type(uint128).max : 0;

            frozen.beginFlashLoanPhase();
            deal(USDC, address(frozen), amountIn);

            _probeFakeCallback(m, seed);

            (bool ok, , bytes4 sel) = frozen.executeSingleSwapFromFlash(amountIn, minOut);
            if (ok) {
                ++m.swapSuccessCount;
                frozen.finalizeExecution();
            } else {
                ++m.swapRevertCount;
                if (sel == MevBotFortressUniV3Frozen.SlippageTriggered.selector) {
                    ++m.slippageRevertCount;
                }
                frozen.cancelFlashLoanPhase();
            }

            _assertEndInvariants(m);
        }

        assertGe(m.swapSuccessCount, 100, "real swap success < 100");
        assertGt(m.swapRevertCount, 0, "no swap revert observed");
        assertEq(m.callbackMismatchCount, iterations, "fake callback mismatch count unexpected");
        assertEq(m.nonIdleEndCount, 0, "stuck state detected");
        assertEq(m.residualBalanceViolations, 0, "residual balances detected");
    }

    function test_frozen_phase2_reduced_stress() public {
        uint256 iterations = 300;

        for (uint256 i = 0; i < iterations; ++i) {
            uint256 seed = uint256(keccak256(abi.encodePacked("FROZEN_P2", i)));
            uint256 amountIn = 200_000 + (seed % 3_000_000);
            uint256 minOut = (seed & 1 == 0) ? 0 : 1;

            frozen.beginFlashLoanPhase();
            deal(USDC, address(frozen), amountIn);

            (bool ok, , ) = frozen.executeSingleSwapFromFlash(amountIn, minOut);
            if (ok) {
                frozen.finalizeExecution();
            } else {
                frozen.cancelFlashLoanPhase();
            }

            assertEq(uint256(frozen.state()), uint256(MevBotFortressUniV3Frozen.ExecState.Idle));
            assertEq(IERC20FrozenRead(USDC).balanceOf(address(frozen)), 0);
            assertEq(IERC20FrozenRead(WETH).balanceOf(address(frozen)), 0);
            assertEq(address(frozen).balance, 0);
        }
    }

    function test_frozen_phase4_dry_run_guardrails_and_circuit_breaker() public {
        uint256 consecutiveFailures;

        for (uint256 i = 0; i < 20; ++i) {
            if (frozen.paused()) break;

            vm.roll(block.number + 1);

            uint256 amountIn = 0.001 ether + (i * 0.0003 ether);
            if (amountIn > 0.01 ether) amountIn = 0.01 ether;

            uint256 minOut = (i == 5 || i == 6 || i == 7) ? type(uint128).max : 0;

            frozen.beginFlashLoanPhase();
            deal(USDC, address(frozen), amountIn * 1e6 / 1e18);

            (bool ok, , ) = frozen.executeSingleSwapFromFlash(amountIn * 1e6 / 1e18, minOut);
            if (ok) {
                consecutiveFailures = 0;
                frozen.finalizeExecution();
            } else {
                consecutiveFailures++;
                frozen.cancelFlashLoanPhase();
            }
        }

        assertTrue(frozen.paused(), "circuit breaker did not pause");
        assertTrue(frozen.circuitBreakerTripped(), "circuit breaker flag not set");
        assertGe(frozen.consecutiveLosses(), 3, "consecutive loss threshold not reached");
    }

    function test_negative_wrong_callback_sender_reverts() public {
        bytes memory fakeData = abi.encode(uint256(1), USDC, WETH, FEE_TIER);
        vm.expectRevert(MevBotFortressUniV3Frozen.WrongExecutionState.selector);
        frozen.uniswapV3SwapCallback(1, -1, fakeData);
    }

    function test_negative_manual_eth_send_then_flush() public {
        vm.deal(address(this), 1 ether);

        uint256 beforeBal = address(frozen).balance;
        (bool ok, ) = address(frozen).call{value: 0.1 ether}("");
        assertTrue(ok, "manual ETH send failed");
        assertEq(address(frozen).balance, beforeBal + 0.1 ether, "unexpected ETH delta");

        frozen.beginFlashLoanPhase();
        frozen.cancelFlashLoanPhase();

        assertEq(address(frozen).balance, 0, "manual ETH was not flushed");
    }

    function test_negative_reentrancy_attempt_reverts() public {
        frozen.beginFlashLoanPhase();
        vm.expectRevert(MevBotFortressUniV3Frozen.WrongExecutionState.selector);
        frozen.beginFlashLoanPhase();
        frozen.cancelFlashLoanPhase();
    }

    function test_negative_slippage_breach_reverts_path() public {
        frozen.beginFlashLoanPhase();
        deal(USDC, address(frozen), 2_000_000);

        (bool ok, , bytes4 sel) = frozen.executeSingleSwapFromFlash(2_000_000, type(uint128).max);
        assertFalse(ok, "slippage breach should fail");
        assertEq(sel, MevBotFortressUniV3Frozen.SlippageTriggered.selector);

        frozen.cancelFlashLoanPhase();
        assertEq(uint256(frozen.state()), uint256(MevBotFortressUniV3Frozen.ExecState.Idle));
    }

    function _probeFakeCallback(Metrics memory m, uint256 seed) internal {
        int256 amount0Delta = (seed & 1 == 0) ? int256(1) : int256(-1);
        int256 amount1Delta = (seed & 1 == 0) ? int256(-1) : int256(1);

        bytes memory fakeData = abi.encode(uint256(777), USDC, WETH, FEE_TIER);
        (bool ok, ) = address(frozen).call(
            abi.encodeWithSelector(
                MevBotFortressUniV3Frozen.uniswapV3SwapCallback.selector,
                amount0Delta,
                amount1Delta,
                fakeData
            )
        );

        if (!ok) ++m.callbackMismatchCount;
    }

    function _assertEndInvariants(Metrics memory m) internal {
        if (uint256(frozen.state()) != uint256(MevBotFortressUniV3Frozen.ExecState.Idle)) {
            ++m.nonIdleEndCount;
        }

        if (
            IERC20FrozenRead(USDC).balanceOf(address(frozen)) != 0 ||
            IERC20FrozenRead(WETH).balanceOf(address(frozen)) != 0 ||
            address(frozen).balance != 0
        ) {
            ++m.residualBalanceViolations;
        }

        assertEq(uint256(frozen.state()), uint256(MevBotFortressUniV3Frozen.ExecState.Idle));
        assertEq(IERC20FrozenRead(USDC).balanceOf(address(frozen)), 0);
        assertEq(IERC20FrozenRead(WETH).balanceOf(address(frozen)), 0);
        assertEq(address(frozen).balance, 0);
    }
}