// SPDX-License-Identifier: MIT
pragma solidity ^0.8.20;

import "forge-std/Test.sol";
import "../contracts/MevBotFortressUniV3Single.sol";

interface IERC20Read {
    function balanceOf(address account) external view returns (uint256);
}

contract Phase4DryRunProtocolTest is Test {
    receive() external payable {}
    struct Metrics {
        uint256 attempts;
        uint256 successCount;
        uint256 revertCount;
        uint256 slippageRevertCount;
        uint256 unexpectedRevertCount;
        uint256 autoDisableCount;
        uint256 maxConsecutiveLosses;
        uint256 residualBalanceViolations;
        uint256 nonIdleEndCount;
    }

    address internal constant USDC = 0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48;
    address internal constant WETH = 0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2;
    address internal constant UNISWAP_V3_FACTORY = 0x1F98431c8aD98523631AE4a59f267346ea31F984;
    bytes32 internal constant UNISWAP_V3_INIT_CODE_HASH = 0xe34f199b19b2b4f47f68442619d555527d244f78a3297ea89325f843f87b8b54;

    uint24 internal constant FEE_TIER = 500;
    uint256 internal constant MAX_PER_SWAP = 0.01 ether;
    uint256 internal constant MAX_SWAPS = 80;
    uint256 internal constant GAS_CAP = 300_000;

    MevBotFortressUniV3Single internal fortress;

    function setUp() public {
        vm.createSelectFork(vm.rpcUrl("mainnet"));
        fortress = new MevBotFortressUniV3Single(WETH, UNISWAP_V3_FACTORY, UNISWAP_V3_INIT_CODE_HASH);

        address pool = fortress.computePool(USDC, WETH, FEE_TIER);
        assertGt(pool.code.length, 0, "pool missing code");
    }

    function test_phase4_dry_run_protocol_guardrails_and_monitoring() public {
        Metrics memory m;

        bool disabled;
        uint256 consecutiveLosses;
        uint256 lastSwapBlock;

        for (uint256 i = 0; i < MAX_SWAPS; ++i) {
            if (disabled) break;

            vm.roll(block.number + 1);
            assertGt(block.number, lastSwapBlock, "more than 1 swap per block");
            lastSwapBlock = block.number;

            uint256 seed = uint256(keccak256(abi.encodePacked("PHASE4", i)));
            uint256 amountIn = 0.001 ether + (seed % 0.009 ether);
            assertLe(amountIn, MAX_PER_SWAP, "0.01 ETH ceiling exceeded");

            bool forceLoss = (i == 10 || i == 11 || i == 12) || ((seed & 0x1F) == 0);
            uint256 minOut = forceLoss ? type(uint128).max : 0;

            fortress.beginFlashLoanPhase();
            deal(WETH, address(fortress), amountIn);

            ++m.attempts;
            (bool ok, bytes memory ret) = address(fortress).call{gas: GAS_CAP}(
                abi.encodeWithSelector(
                    MevBotFortressUniV3Single.executeSingleSwapFromFlash.selector,
                    WETH,
                    USDC,
                    FEE_TIER,
                    amountIn,
                    minOut
                )
            );

            if (ok) {
                ++m.successCount;
                consecutiveLosses = 0;
                fortress.finalizeExecution();
            } else {
                ++m.revertCount;
                ++consecutiveLosses;

                bytes4 selector = _errorSelector(ret);
                if (selector == MevBotFortressUniV3Single.SlippageTriggered.selector) {
                    ++m.slippageRevertCount;
                } else {
                    ++m.unexpectedRevertCount;
                }

                fortress.cancelFlashLoanPhase(WETH, USDC);
            }

            if (consecutiveLosses > m.maxConsecutiveLosses) m.maxConsecutiveLosses = consecutiveLosses;
            if (consecutiveLosses >= 3) {
                disabled = true;
                ++m.autoDisableCount;
            }

            _assertEndInvariants(m);
        }

        uint256 inclusionBps = m.attempts == 0 ? 0 : (m.successCount * 10_000) / m.attempts;

        emit log_named_uint("attempts", m.attempts);
        emit log_named_uint("successCount", m.successCount);
        emit log_named_uint("revertCount", m.revertCount);
        emit log_named_uint("slippageRevertCount", m.slippageRevertCount);
        emit log_named_uint("unexpectedRevertCount", m.unexpectedRevertCount);
        emit log_named_uint("inclusionSuccessBps", inclusionBps);
        emit log_named_uint("maxConsecutiveLosses", m.maxConsecutiveLosses);
        emit log_named_uint("autoDisableCount", m.autoDisableCount);
        emit log_named_uint("residual balance violations", m.residualBalanceViolations);
        emit log_named_uint("state != Idle end count", m.nonIdleEndCount);

        assertGt(m.attempts, 10, "too few dry-run attempts");
        assertEq(m.autoDisableCount, 1, "auto-disable did not trigger exactly once");
        assertGe(m.maxConsecutiveLosses, 3, "loss clustering not detected");
        assertEq(m.unexpectedRevertCount, 0, "unexpected revert cluster detected");
        assertEq(m.nonIdleEndCount, 0, "state stuck after iteration");
        assertEq(m.residualBalanceViolations, 0, "residual balances remain");
    }

    function _assertEndInvariants(Metrics memory m) internal {
        if (uint256(fortress.state()) != uint256(MevBotFortressUniV3Single.ExecState.Idle)) {
            ++m.nonIdleEndCount;
        }

        if (
            IERC20Read(USDC).balanceOf(address(fortress)) != 0 ||
            IERC20Read(WETH).balanceOf(address(fortress)) != 0 ||
            address(fortress).balance != 0
        ) {
            ++m.residualBalanceViolations;
        }

        assertEq(uint256(fortress.state()), uint256(MevBotFortressUniV3Single.ExecState.Idle));
        assertEq(IERC20Read(USDC).balanceOf(address(fortress)), 0);
        assertEq(IERC20Read(WETH).balanceOf(address(fortress)), 0);
        assertEq(address(fortress).balance, 0);
    }

    function _errorSelector(bytes memory data) internal pure returns (bytes4 selector) {
        if (data.length < 4) return bytes4(0);
        assembly {
            selector := mload(add(data, 32))
        }
    }
}