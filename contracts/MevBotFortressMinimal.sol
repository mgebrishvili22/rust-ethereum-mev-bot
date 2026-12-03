// SPDX-License-Identifier: MIT
pragma solidity ^0.8.20;

interface IERC20Minimal {
    function balanceOf(address account) external view returns (uint256);
    function transfer(address to, uint256 amount) external returns (bool);
}

contract MevBotFortressMinimal {
    enum ExecState {
        Idle,
        FlashLoanActive,
        SwapActive,
        Settling
    }

    struct ExecContext {
        uint256 nonce;
        address expectedPool;
        address tokenIn;
        address tokenOut;
        uint24 feeTier;
        uint256 amountIn;
    }

    address public immutable owner;
    address public immutable WETH;

    ExecState private _state;
    ExecContext private _ctx;

    uint256 private _execNonce;
    uint256 private _activeNonce;
    uint256 private _equityStart;
    uint256 private _minProfit;

    error Unauthorized();
    error WrongExecutionState();
    error InvalidPool();
    error InvalidFeeTier();
    error InvalidTokenPair();
    error InvalidDeltas();
    error NonceMismatch();
    error TransferFailed();
    error NetEquityInvariantBroken();
    error ResidualBalance();

    modifier onlyOwner() {
        if (msg.sender != owner) revert Unauthorized();
        _;
    }

    modifier onlyInState(ExecState requiredState) {
        if (_state != requiredState) revert WrongExecutionState();
        _;
    }

    constructor(address weth) {
        owner = msg.sender;
        WETH = weth;
        _state = ExecState.Idle;
    }

    function state() external view returns (ExecState) {
        return _state;
    }

    function activeNonce() external view returns (uint256) {
        return _activeNonce;
    }

    function beginFlashLoanPhase() external onlyOwner onlyInState(ExecState.Idle) {
        _execNonce++;
        _activeNonce = _execNonce;
        _equityStart = _equity();
        _state = ExecState.FlashLoanActive;
    }

    function endFlashLoanPhase() external onlyOwner onlyInState(ExecState.FlashLoanActive) {
        _activeNonce = 0;
        _state = ExecState.Idle;
    }

    function beginExecution(
        address expectedPool,
        address tokenIn,
        address tokenOut,
        uint24 feeTier,
        uint256 amountIn,
        uint256 minProfit
    ) external onlyOwner onlyInState(ExecState.Idle) {
        _execNonce++;
        _activeNonce = _execNonce;
        _ctx = ExecContext({
            nonce: _activeNonce,
            expectedPool: expectedPool,
            tokenIn: tokenIn,
            tokenOut: tokenOut,
            feeTier: feeTier,
            amountIn: amountIn
        });

        _equityStart = _equity();
        _minProfit = minProfit;
        _state = ExecState.SwapActive;
    }

    function dexSwapCallback(
        uint256 nonce,
        address token0,
        address token1,
        uint24 feeTier,
        int256 amount0Delta,
        int256 amount1Delta
    ) external onlyInState(ExecState.SwapActive) {
        if (nonce != _activeNonce) revert NonceMismatch();
        if (msg.sender != _ctx.expectedPool) revert InvalidPool();
        if (feeTier != _ctx.feeTier) revert InvalidFeeTier();

        (address a, address b) = token0 < token1 ? (token0, token1) : (token1, token0);
        (address c, address d) = _ctx.tokenIn < _ctx.tokenOut ? (_ctx.tokenIn, _ctx.tokenOut) : (_ctx.tokenOut, _ctx.tokenIn);
        if (a != c || b != d) revert InvalidTokenPair();

        if (amount0Delta <= 0 && amount1Delta <= 0) revert InvalidDeltas();

        _safeTransferExact(_ctx.tokenIn, _ctx.expectedPool, _ctx.amountIn);
        _state = ExecState.Settling;
    }

    function finalizeExecution() external onlyOwner onlyInState(ExecState.Settling) {
        _assertNetProfitAfterRepay(_minProfit);
        _flushToOwner();

        delete _ctx;
        _activeNonce = 0;
        _minProfit = 0;
        _state = ExecState.Idle;
    }

    function _assertNetProfitAfterRepay(uint256 minProfit) internal view {
        uint256 equityEnd = _equity();
        if (equityEnd < _equityStart + minProfit) revert NetEquityInvariantBroken();
    }

    function _equity() internal view returns (uint256) {
        return IERC20Minimal(WETH).balanceOf(address(this)) + address(this).balance;
    }

    function _safeTransferExact(address token, address to, uint256 amount) internal {
        uint256 balanceBefore = IERC20Minimal(token).balanceOf(address(this));
        bool ok = IERC20Minimal(token).transfer(to, amount);
        if (!ok) revert TransferFailed();
        uint256 balanceAfter = IERC20Minimal(token).balanceOf(address(this));

        if (balanceAfter > balanceBefore) revert TransferFailed();
        uint256 debited = balanceBefore - balanceAfter;
        if (debited > amount + 1) revert TransferFailed();
    }

    function _flushToOwner() internal {
        uint256 wethBalance = IERC20Minimal(WETH).balanceOf(address(this));
        if (wethBalance > 0) {
            bool okWeth = IERC20Minimal(WETH).transfer(owner, wethBalance);
            if (!okWeth) revert TransferFailed();
        }

        uint256 ethBalance = address(this).balance;
        if (ethBalance > 0) {
            (bool okEth, ) = payable(owner).call{value: ethBalance}("");
            if (!okEth) revert TransferFailed();
        }

        if (IERC20Minimal(WETH).balanceOf(address(this)) != 0 || address(this).balance != 0) {
            revert ResidualBalance();
        }
    }

    receive() external payable {}
}
