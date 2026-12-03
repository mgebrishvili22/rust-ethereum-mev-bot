// SPDX-License-Identifier: MIT
pragma solidity ^0.8.20;

import "forge-std/Test.sol";
import "../contracts/MevBotFortressMinimal.sol";

contract ForkMockERC20 {
    mapping(address => uint256) public balanceOf;

    function mint(address to, uint256 amount) external {
        balanceOf[to] += amount;
    }

    function transfer(address to, uint256 amount) external returns (bool) {
        require(balanceOf[msg.sender] >= amount, "insufficient");
        unchecked {
            balanceOf[msg.sender] -= amount;
            balanceOf[to] += amount;
        }
        return true;
    }
}

contract ReentrantToken {
    mapping(address => uint256) public balanceOf;

    address public fortress;
    address public pool;
    address public weth;

    uint24 public feeTier;
    uint256 public amountIn;
    uint256 public minProfit;

    uint8 public mode;
    bool internal _inTransfer;

    bool public lastAttackCallOk;
    bytes4 public lastAttackErrorSelector;

    function configure(
        address fortress_,
        address pool_,
        address weth_,
        uint24 feeTier_,
        uint256 amountIn_,
        uint256 minProfit_,
        uint8 mode_
    ) external {
        fortress = fortress_;
        pool = pool_;
        weth = weth_;
        feeTier = feeTier_;
        amountIn = amountIn_;
        minProfit = minProfit_;
        mode = mode_;
        lastAttackCallOk = false;
        lastAttackErrorSelector = bytes4(0);
    }

    function mint(address to, uint256 amount) external {
        balanceOf[to] += amount;
    }

    function transfer(address to, uint256 amount) external returns (bool) {
        require(balanceOf[msg.sender] >= amount, "insufficient");
        unchecked {
            balanceOf[msg.sender] -= amount;
            balanceOf[to] += amount;
        }

        if (!_inTransfer && mode != 0 && fortress != address(0)) {
            _inTransfer = true;

            bytes memory payload;
            if (mode == 1) {
                payload = abi.encodeWithSelector(MevBotFortressMinimal.finalizeExecution.selector);
            } else if (mode == 2) {
                payload = abi.encodeWithSelector(
                    MevBotFortressMinimal.beginExecution.selector,
                    pool,
                    address(this),
                    weth,
                    feeTier,
                    amountIn,
                    minProfit
                );
            } else {
                payload = abi.encodeWithSelector(MevBotFortressMinimal.beginFlashLoanPhase.selector);
            }

            (bool ok, bytes memory ret) = fortress.call(payload);
            lastAttackCallOk = ok;
            if (!ok && ret.length >= 4) {
                bytes4 selector;
                assembly {
                    selector := mload(add(ret, 32))
                }
                lastAttackErrorSelector = selector;
            }

            _inTransfer = false;
        }

        return true;
    }
}

contract MockPoolCaller {
    function callSwapCallback(
        MevBotFortressMinimal fortress,
        uint256 nonce,
        address token0,
        address token1,
        uint24 feeTier,
        int256 amount0Delta,
        int256 amount1Delta
    ) external {
        fortress.dexSwapCallback(nonce, token0, token1, feeTier, amount0Delta, amount1Delta);
    }
}

contract ForkStressHarnessTest is Test {
    struct Metrics {
        uint256 gasUsedTotal;
        uint256 gasUsedMax;
        uint256 revertCount;
        uint256 finalizeRevertCount;
        uint256 residualBalanceViolations;
        uint256 nonIdleEndCount;
    }

    MevBotFortressMinimal internal fortress;
    ForkMockERC20 internal weth;
    ReentrantToken internal tokenIn;
    MockPoolCaller internal pool;

    function setUp() public {
        vm.createSelectFork(vm.rpcUrl("mainnet"));

        weth = new ForkMockERC20();
        tokenIn = new ReentrantToken();
        pool = new MockPoolCaller();
        fortress = new MevBotFortressMinimal(address(weth));
    }

    function test_phase2_fork_randomized_stress_harness_1000plus() public {
        uint256 iterations = 1200;
        Metrics memory m;

        for (uint256 i = 0; i < iterations; ++i) {
            uint256 seed = uint256(keccak256(abi.encodePacked("PHASE2", i)));
            uint256 gasStart = gasleft();

            _runIteration(seed, m);

            uint256 gasUsed = gasStart - gasleft();
            m.gasUsedTotal += gasUsed;
            if (gasUsed > m.gasUsedMax) m.gasUsedMax = gasUsed;

            _assertTerminalInvariants(m);
        }

        uint256 avgGas = m.gasUsedTotal / iterations;

        emit log_named_uint("iterations", iterations);
        emit log_named_uint("gasUsed avg", avgGas);
        emit log_named_uint("gasUsed max", m.gasUsedMax);
        emit log_named_uint("revert count", m.revertCount);
        emit log_named_uint("finalize revert count", m.finalizeRevertCount);
        emit log_named_uint("residual balance violations", m.residualBalanceViolations);
        emit log_named_uint("state != Idle end count", m.nonIdleEndCount);

        assertEq(m.nonIdleEndCount, 0, "non-idle state at iteration end");
        assertEq(m.residualBalanceViolations, 0, "residual balance violation");
        assertGt(m.revertCount, 0, "no injected reverts observed");
        assertGt(m.finalizeRevertCount, 0, "no finalize reverts observed");
        assertLt(m.gasUsedMax, avgGas * 4 + 100_000, "gas snapshot unstable");
    }

    function _runIteration(uint256 seed, Metrics memory m) internal {
        uint24 feeTier = uint24(_randInRange(seed, 500, 3000));
        uint256 amountIn = _randInRange(seed >> 2, 1e9, 1e15);
        uint256 minProfit = (seed & 1 == 0) ? 0 : 1;

        if ((seed & 0x2) != 0) {
            _injectIdleToFlashLoanInterrupt(seed, m);
            fortress.beginFlashLoanPhase();

            _injectFlashLoanBoundaryInterrupts(seed, feeTier, amountIn, minProfit, m);

            fortress.endFlashLoanPhase();
        }

        tokenIn.mint(address(fortress), amountIn);

        fortress.beginExecution(address(pool), address(tokenIn), address(weth), feeTier, amountIn, minProfit);

        if ((seed & 0x4) != 0) {
            _expectRevertCount(
                address(fortress),
                abi.encodeWithSelector(
                    MevBotFortressMinimal.beginExecution.selector,
                    address(pool),
                    address(tokenIn),
                    address(weth),
                    feeTier,
                    amountIn,
                    minProfit
                ),
                MevBotFortressMinimal.WrongExecutionState.selector,
                m
            );
        }

        if ((seed & 0x8) != 0) {
            _expectRevertCount(
                address(fortress),
                abi.encodeWithSelector(MevBotFortressMinimal.beginFlashLoanPhase.selector),
                MevBotFortressMinimal.WrongExecutionState.selector,
                m
            );
        }

        uint8 reentryMode = uint8(_randInRange(seed >> 3, 0, 3));
        tokenIn.configure(address(fortress), address(pool), address(weth), feeTier, amountIn, minProfit, reentryMode);

        (address token0, address token1) = (seed & 0x10 == 0)
            ? (address(tokenIn), address(weth))
            : (address(weth), address(tokenIn));

        (int256 amount0Delta, int256 amount1Delta) = (seed & 0x20 == 0) ? (int256(1), int256(-1)) : (int256(-1), int256(1));

        uint256 callbackGas = _randInRange(seed >> 4, 250_000, 1_200_000);
        (bool callbackOk, ) = address(pool).call{gas: callbackGas}(
            abi.encodeWithSelector(
                MockPoolCaller.callSwapCallback.selector,
                fortress,
                fortress.activeNonce(),
                token0,
                token1,
                feeTier,
                amount0Delta,
                amount1Delta
            )
        );
        assertTrue(callbackOk, "callback should succeed");

        if (reentryMode != 0) {
            assertFalse(tokenIn.lastAttackCallOk(), "reentrant call unexpectedly succeeded");
            assertEq(tokenIn.lastAttackErrorSelector(), MevBotFortressMinimal.Unauthorized.selector, "unexpected reentry error");
            ++m.revertCount;
        }

        uint256 finalizeGas = _randInRange(seed >> 5, 150_000, 1_000_000);
        (bool finalizeOk, bytes memory finalizeRet) = address(fortress).call{gas: finalizeGas}(
            abi.encodeWithSelector(MevBotFortressMinimal.finalizeExecution.selector)
        );

        if (!finalizeOk) {
            bytes4 sel = _errorSelector(finalizeRet);
            assertEq(sel, MevBotFortressMinimal.NetEquityInvariantBroken.selector, "unexpected finalize revert selector");
            ++m.revertCount;
            ++m.finalizeRevertCount;

            weth.mint(address(fortress), minProfit + 1);
            fortress.finalizeExecution();
        }
    }

    function _injectIdleToFlashLoanInterrupt(uint256 seed, Metrics memory m) internal {
        if ((seed & 0x40) == 0) return;

        vm.prank(address(0xBEEF));
        _expectRevertCount(
            address(fortress),
            abi.encodeWithSelector(MevBotFortressMinimal.beginFlashLoanPhase.selector),
            MevBotFortressMinimal.Unauthorized.selector,
            m
        );
    }

    function _injectFlashLoanBoundaryInterrupts(
        uint256 seed,
        uint24 feeTier,
        uint256 amountIn,
        uint256 minProfit,
        Metrics memory m
    ) internal {
        if ((seed & 0x80) != 0) {
            _expectRevertCount(
                address(fortress),
                abi.encodeWithSelector(
                    MevBotFortressMinimal.beginExecution.selector,
                    address(pool),
                    address(tokenIn),
                    address(weth),
                    feeTier,
                    amountIn,
                    minProfit
                ),
                MevBotFortressMinimal.WrongExecutionState.selector,
                m
            );
        }

        if ((seed & 0x100) != 0) {
            _expectRevertCount(
                address(fortress),
                abi.encodeWithSelector(MevBotFortressMinimal.finalizeExecution.selector),
                MevBotFortressMinimal.WrongExecutionState.selector,
                m
            );
        }
    }

    function _expectRevertCount(
        address target,
        bytes memory payload,
        bytes4 expectedSelector,
        Metrics memory m
    ) internal {
        (bool ok, bytes memory ret) = target.call(payload);
        assertFalse(ok, "expected call to revert");
        assertEq(_errorSelector(ret), expectedSelector, "unexpected error selector");
        ++m.revertCount;
    }

    function _assertTerminalInvariants(Metrics memory m) internal {
        if (uint256(fortress.state()) != uint256(MevBotFortressMinimal.ExecState.Idle)) {
            ++m.nonIdleEndCount;
        }
        if (weth.balanceOf(address(fortress)) != 0 || address(fortress).balance != 0) {
            ++m.residualBalanceViolations;
        }

        assertEq(uint256(fortress.state()), uint256(MevBotFortressMinimal.ExecState.Idle));
        assertEq(weth.balanceOf(address(fortress)), 0);
        assertEq(address(fortress).balance, 0);
    }

    function _errorSelector(bytes memory data) internal pure returns (bytes4 selector) {
        if (data.length < 4) return bytes4(0);
        assembly {
            selector := mload(add(data, 32))
        }
    }

    function _randInRange(uint256 seed, uint256 minV, uint256 maxV) internal pure returns (uint256) {
        return minV + (seed % (maxV - minV + 1));
    }
}