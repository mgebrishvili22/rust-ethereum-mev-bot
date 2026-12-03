// SPDX-License-Identifier: MIT
pragma solidity ^0.8.20;

import "forge-std/Test.sol";
import "../contracts/MevBotFortressUniV3Single.sol";

interface IERC20BalanceOnly {
    function balanceOf(address account) external view returns (uint256);
}

contract Phase3UniV3RealSwapTest is Test {
    receive() external payable {}
    struct Metrics {
        uint256 gasUsedTotal;
        uint256 gasUsedMax;
        uint256 swapSuccessCount;
        uint256 swapRevertCount;
        uint256 callbackMismatchCount;
        uint256 callbackUnexpectedAcceptCount;
        uint256 slippageTriggerRevertCount;
        uint256 residualBalanceViolations;
        uint256 nonIdleEndCount;
    }

    address internal constant USDC = 0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48;
    address internal constant WETH = 0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2;
    address internal constant UNISWAP_V3_FACTORY = 0x1F98431c8aD98523631AE4a59f267346ea31F984;
    bytes32 internal constant UNISWAP_V3_INIT_CODE_HASH = 0xe34f199b19b2b4f47f68442619d555527d244f78a3297ea89325f843f87b8b54;

    uint24 internal constant FEE_TIER = 500;
    uint256 internal constant PHASE2_AVG_GAS_BASELINE = 249662;

    MevBotFortressUniV3Single internal fortress;

    function setUp() public {
        vm.createSelectFork(vm.rpcUrl("mainnet"));
        fortress = new MevBotFortressUniV3Single(WETH, UNISWAP_V3_FACTORY, UNISWAP_V3_INIT_CODE_HASH);

        address pool = fortress.computePool(USDC, WETH, FEE_TIER);
        assertGt(pool.code.length, 0, "computed pool missing code");
    }

    function test_phase3_univ3_single_real_pool_harness() public {
        uint256 iterations = 140;
        Metrics memory m;

        for (uint256 i = 0; i < iterations; ++i) {
            uint256 seed = uint256(keccak256(abi.encodePacked("PHASE3", i)));

            uint256 amountIn = 1_000_000 + (seed % 4_000_000);
            bool forceSlippage = (seed & 0x7) == 0;
            uint256 minOut = forceSlippage ? type(uint128).max : 0;

            fortress.beginFlashLoanPhase();
            deal(USDC, address(fortress), amountIn);

            _probeCallbackMismatch(m, seed);

            uint256 gasStart = gasleft();
            (bool ok, bytes memory ret) = address(fortress).call(
                abi.encodeWithSelector(
                    MevBotFortressUniV3Single.executeSingleSwapFromFlash.selector,
                    USDC,
                    WETH,
                    FEE_TIER,
                    amountIn,
                    minOut
                )
            );
            uint256 gasUsed = gasStart - gasleft();
            m.gasUsedTotal += gasUsed;
            if (gasUsed > m.gasUsedMax) m.gasUsedMax = gasUsed;

            if (ok) {
                ++m.swapSuccessCount;
                fortress.finalizeExecution();
            } else {
                ++m.swapRevertCount;
                bytes4 selector = _errorSelector(ret);
                if (selector == MevBotFortressUniV3Single.SlippageTriggered.selector) {
                    ++m.slippageTriggerRevertCount;
                }
                fortress.cancelFlashLoanPhase(USDC, WETH);
            }

            _assertEndInvariants(m);
        }

        uint256 avgGas = m.gasUsedTotal / iterations;
        int256 gasDeltaVsPhase2 = int256(avgGas) - int256(PHASE2_AVG_GAS_BASELINE);

        emit log_named_uint("iterations", iterations);
        emit log_named_uint("swap success count", m.swapSuccessCount);
        emit log_named_uint("swap revert count", m.swapRevertCount);
        emit log_named_uint("callback mismatch count", m.callbackMismatchCount);
        emit log_named_uint("slippage-trigger revert count", m.slippageTriggerRevertCount);
        emit log_named_uint("gasUsed avg", avgGas);
        emit log_named_uint("gasUsed max", m.gasUsedMax);
        emit log_named_int("gas delta vs phase2", gasDeltaVsPhase2);
        emit log_named_uint("residual balance violations", m.residualBalanceViolations);
        emit log_named_uint("state != Idle end count", m.nonIdleEndCount);
        emit log_named_uint("unexpected callback accept count", m.callbackUnexpectedAcceptCount);

        assertGe(m.swapSuccessCount, 100, "less than 100 real swap executions");
        assertGt(m.swapRevertCount, 0, "no swap revert observed");
        assertGt(m.slippageTriggerRevertCount, 0, "no slippage-trigger revert observed");
        assertEq(m.callbackUnexpectedAcceptCount, 0, "unexpected callback accepted");
        assertEq(m.nonIdleEndCount, 0, "state stuck after iteration");
        assertEq(m.residualBalanceViolations, 0, "residual balance violation");
    }

    function _probeCallbackMismatch(Metrics memory m, uint256 seed) internal {
        int256 amount0Delta = (seed & 1 == 0) ? int256(1) : int256(-1);
        int256 amount1Delta = (seed & 1 == 0) ? int256(-1) : int256(1);

        bytes memory fakeData = abi.encode(uint256(777), USDC, WETH, FEE_TIER);
        (bool ok, ) = address(fortress).call(
            abi.encodeWithSelector(
                MevBotFortressUniV3Single.uniswapV3SwapCallback.selector,
                amount0Delta,
                amount1Delta,
                fakeData
            )
        );

        if (ok) {
            ++m.callbackUnexpectedAcceptCount;
        } else {
            ++m.callbackMismatchCount;
        }
    }

    function _assertEndInvariants(Metrics memory m) internal {
        if (uint256(fortress.state()) != uint256(MevBotFortressUniV3Single.ExecState.Idle)) {
            ++m.nonIdleEndCount;
        }

        if (
            IERC20BalanceOnly(USDC).balanceOf(address(fortress)) != 0 ||
            IERC20BalanceOnly(WETH).balanceOf(address(fortress)) != 0 ||
            address(fortress).balance != 0
        ) {
            ++m.residualBalanceViolations;
        }

        assertEq(uint256(fortress.state()), uint256(MevBotFortressUniV3Single.ExecState.Idle));
        assertEq(IERC20BalanceOnly(USDC).balanceOf(address(fortress)), 0);
        assertEq(IERC20BalanceOnly(WETH).balanceOf(address(fortress)), 0);
        assertEq(address(fortress).balance, 0);
    }

    function _errorSelector(bytes memory data) internal pure returns (bytes4 selector) {
        if (data.length < 4) return bytes4(0);
        assembly {
            selector := mload(add(data, 32))
        }
    }
}
