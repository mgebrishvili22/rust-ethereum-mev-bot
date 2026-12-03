// SPDX-License-Identifier: MIT
pragma solidity ^0.8.20;

interface IERC20Frozen {
    function balanceOf(address account) external view returns (uint256);
    function transfer(address to, uint256 amount) external returns (bool);
}

interface IUniswapV3PoolFrozen {
    function swap(
        address recipient,
        bool zeroForOne,
        int256 amountSpecified,
        uint160 sqrtPriceLimitX96,
        bytes calldata data
    ) external returns (int256 amount0, int256 amount1);
}

contract MevBotFortressUniV3Frozen {
    enum ExecState {
        Idle,
        FlashLoanActive,
        SwapActive,
        Settling
    }

    struct ExecContext {
        uint256 nonce;
        uint256 amountIn;
    }

    address public immutable owner;
    address public immutable FACTORY;
    bytes32 public immutable INIT_CODE_HASH;
    address public immutable TOKEN_IN;
    address public immutable TOKEN_OUT;
    uint24 public immutable FEE_TIER;
    address public immutable COMPUTED_POOL;
    address public immutable WETH;

    uint256 public immutable MAX_CONSECUTIVE_LOSSES;
    uint256 public immutable MAX_UNEXPECTED_REVERTS;
    uint256 public immutable GAS_SPIKE_THRESHOLD;

    uint256 private constant MIN_SQRT_RATIO_PLUS_ONE = 4295128740;
    uint256 private constant MAX_SQRT_RATIO_MINUS_ONE = 1461446703485210103287273052203988822378723970341;

    ExecState private _state;
    ExecContext private _ctx;

    uint256 private _execNonce;
    uint256 private _activeNonce;

    bool public paused;
    bool public circuitBreakerTripped;
    uint256 public consecutiveLosses;
    uint256 public unexpectedRevertCluster;
    uint256 public lastGasUsed;

    bool private _locked;

    error Unauthorized();
    error WrongExecutionState();
    error InvalidPool();
    error InvalidFeeTier();
    error InvalidTokenPair();
    error InvalidDeltas();
    error NonceMismatch();
    error TransferFailed();
    error SlippageTriggered();
    error ResidualBalance();
    error Paused();
    error CircuitBreakerActive();
    error ReentrancyBlocked();

    modifier onlyOwner() {
        if (msg.sender != owner) revert Unauthorized();
        _;
    }

    modifier onlyInState(ExecState requiredState) {
        if (_state != requiredState) revert WrongExecutionState();
        _;
    }

    modifier whenNotPaused() {
        if (paused) revert Paused();
        _;
    }

    modifier nonReentrant() {
        if (_locked) revert ReentrancyBlocked();
        _locked = true;
        _;
        _locked = false;
    }

    constructor(
        address factory,
        bytes32 initCodeHash,
        address tokenIn,
        address tokenOut,
        uint24 feeTier,
        uint256 maxConsecutiveLosses,
        uint256 maxUnexpectedReverts,
        uint256 gasSpikeThreshold
    ) {
        owner = msg.sender;
        FACTORY = factory;
        INIT_CODE_HASH = initCodeHash;
        TOKEN_IN = tokenIn;
        TOKEN_OUT = tokenOut;
        FEE_TIER = feeTier;
        COMPUTED_POOL = _computePool(tokenIn, tokenOut, feeTier, factory, initCodeHash);
        WETH = tokenIn == tokenOut ? address(0) : (tokenIn < tokenOut ? tokenOut : tokenIn);

        MAX_CONSECUTIVE_LOSSES = maxConsecutiveLosses;
        MAX_UNEXPECTED_REVERTS = maxUnexpectedReverts;
        GAS_SPIKE_THRESHOLD = gasSpikeThreshold;

        if (COMPUTED_POOL.code.length == 0) revert InvalidPool();

        _state = ExecState.Idle;
    }

    function state() external view returns (ExecState) {
        return _state;
    }

    function activeNonce() external view returns (uint256) {
        return _activeNonce;
    }

    function pause() external onlyOwner {
        paused = true;
    }

    function unpause() external onlyOwner {
        if (circuitBreakerTripped) revert CircuitBreakerActive();
        paused = false;
    }

    function resetCircuitBreaker() external onlyOwner {
        circuitBreakerTripped = false;
        paused = false;
        consecutiveLosses = 0;
        unexpectedRevertCluster = 0;
    }

    function beginFlashLoanPhase() external onlyOwner whenNotPaused onlyInState(ExecState.Idle) nonReentrant {
        _state = ExecState.FlashLoanActive;
    }

    function cancelFlashLoanPhase() external onlyOwner onlyInState(ExecState.FlashLoanActive) nonReentrant {
        _flushToOwner();
        _state = ExecState.Idle;
    }

    function executeSingleSwapFromFlash(uint256 amountIn, uint256 minAmountOut)
        external
        onlyOwner
        whenNotPaused
        onlyInState(ExecState.FlashLoanActive)
        nonReentrant
        returns (bool success, uint256 amountOut, bytes4 failureSelector)
    {
        _execNonce++;
        _activeNonce = _execNonce;
        _ctx = ExecContext({nonce: _activeNonce, amountIn: amountIn});
        _state = ExecState.SwapActive;

        bool zeroForOne = _isToken0(TOKEN_IN, TOKEN_OUT);
        uint160 sqrtPriceLimitX96 = zeroForOne
            ? uint160(MIN_SQRT_RATIO_PLUS_ONE)
            : uint160(MAX_SQRT_RATIO_MINUS_ONE);

        uint256 gasStart = gasleft();

        try IUniswapV3PoolFrozen(COMPUTED_POOL).swap(
            address(this),
            zeroForOne,
            int256(amountIn),
            sqrtPriceLimitX96,
            abi.encode(_activeNonce, TOKEN_IN, TOKEN_OUT, FEE_TIER)
        ) returns (int256 amount0, int256 amount1) {
            amountOut = zeroForOne ? uint256(-amount1) : uint256(-amount0);
            if (amountOut < minAmountOut) {
                _state = ExecState.FlashLoanActive;
                failureSelector = SlippageTriggered.selector;
                _registerFailure(failureSelector, gasStart - gasleft());
                return (false, 0, failureSelector);
            }

            _state = ExecState.Settling;
            lastGasUsed = gasStart - gasleft();
            if (lastGasUsed > GAS_SPIKE_THRESHOLD) {
                _tripCircuit();
            }
            return (true, amountOut, bytes4(0));
        } catch (bytes memory reason) {
            _state = ExecState.FlashLoanActive;
            failureSelector = _selector(reason);
            _registerFailure(failureSelector, gasStart - gasleft());
            return (false, 0, failureSelector);
        }
    }

    function uniswapV3SwapCallback(int256 amount0Delta, int256 amount1Delta, bytes calldata data)
        external
        onlyInState(ExecState.SwapActive)
    {
        (uint256 nonce, address tokenIn, address tokenOut, uint24 feeTier) = abi.decode(
            data,
            (uint256, address, address, uint24)
        );

        if (nonce != _activeNonce || nonce != _ctx.nonce) revert NonceMismatch();
        if (feeTier != FEE_TIER) revert InvalidFeeTier();
        if (msg.sender != COMPUTED_POOL) revert InvalidPool();

        (address t0, address t1) = _sort(tokenIn, tokenOut);
        (address e0, address e1) = _sort(TOKEN_IN, TOKEN_OUT);
        if (t0 != e0 || t1 != e1) revert InvalidTokenPair();

        bool onePositive = (amount0Delta > 0 && amount1Delta < 0) || (amount1Delta > 0 && amount0Delta < 0);
        if (!onePositive) revert InvalidDeltas();

        address owedToken = amount0Delta > 0 ? t0 : t1;
        if (owedToken != TOKEN_IN) revert InvalidTokenPair();

        uint256 amountToPay = uint256(amount0Delta > 0 ? amount0Delta : amount1Delta);
        _safeTransferExact(TOKEN_IN, msg.sender, amountToPay);
    }

    function finalizeExecution() external onlyOwner onlyInState(ExecState.Settling) nonReentrant {
        _flushToOwner();
        delete _ctx;
        _activeNonce = 0;
        _state = ExecState.Idle;
        consecutiveLosses = 0;
        unexpectedRevertCluster = 0;
    }

    function _registerFailure(bytes4 selector, uint256 gasUsed) internal {
        lastGasUsed = gasUsed;
        consecutiveLosses++;
        if (selector == SlippageTriggered.selector) {
            unexpectedRevertCluster = 0;
        } else {
            unexpectedRevertCluster++;
        }

        if (
            consecutiveLosses >= MAX_CONSECUTIVE_LOSSES ||
            unexpectedRevertCluster >= MAX_UNEXPECTED_REVERTS ||
            gasUsed > GAS_SPIKE_THRESHOLD
        ) {
            _tripCircuit();
        }
    }

    function _tripCircuit() internal {
        circuitBreakerTripped = true;
        paused = true;
    }

    function _flushToOwner() internal {
        uint256 inBal = IERC20Frozen(TOKEN_IN).balanceOf(address(this));
        if (inBal > 0 && !IERC20Frozen(TOKEN_IN).transfer(owner, inBal)) revert TransferFailed();

        if (TOKEN_OUT != TOKEN_IN) {
            uint256 outBal = IERC20Frozen(TOKEN_OUT).balanceOf(address(this));
            if (outBal > 0 && !IERC20Frozen(TOKEN_OUT).transfer(owner, outBal)) revert TransferFailed();
        }

        uint256 ethBal = address(this).balance;
        if (ethBal > 0) {
            (bool okEth, ) = payable(owner).call{value: ethBal}("");
            if (!okEth) revert TransferFailed();
        }

        if (
            IERC20Frozen(TOKEN_IN).balanceOf(address(this)) != 0 ||
            IERC20Frozen(TOKEN_OUT).balanceOf(address(this)) != 0 ||
            address(this).balance != 0
        ) {
            revert ResidualBalance();
        }
    }

    function _safeTransferExact(address token, address to, uint256 amount) internal {
        uint256 beforeBal = IERC20Frozen(token).balanceOf(address(this));
        bool ok = IERC20Frozen(token).transfer(to, amount);
        if (!ok) revert TransferFailed();
        uint256 afterBal = IERC20Frozen(token).balanceOf(address(this));
        if (afterBal > beforeBal) revert TransferFailed();
        if (beforeBal - afterBal > amount + 1) revert TransferFailed();
    }

    function _computePool(address tokenA, address tokenB, uint24 feeTier, address factory, bytes32 initCodeHash)
        internal
        pure
        returns (address pool)
    {
        (address token0, address token1) = tokenA < tokenB ? (tokenA, tokenB) : (tokenB, tokenA);
        bytes32 salt = keccak256(abi.encode(token0, token1, feeTier));
        pool = address(uint160(uint256(keccak256(abi.encodePacked(hex"ff", factory, salt, initCodeHash)))));
    }

    function _sort(address a, address b) internal pure returns (address, address) {
        return a < b ? (a, b) : (b, a);
    }

    function _isToken0(address tokenIn, address tokenOut) internal pure returns (bool) {
        (address token0, ) = _sort(tokenIn, tokenOut);
        return tokenIn == token0;
    }

    function _selector(bytes memory reason) internal pure returns (bytes4 selector) {
        if (reason.length < 4) return bytes4(0);
        assembly {
            selector := mload(add(reason, 32))
        }
    }

    receive() external payable {}
}