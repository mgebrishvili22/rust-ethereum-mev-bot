// SPDX-License-Identifier: MIT
pragma solidity ^0.8.20;

interface IERC20Like {
    function balanceOf(address account) external view returns (uint256);
    function transfer(address to, uint256 amount) external returns (bool);
}

interface IUniswapV3PoolLike {
    function swap(
        address recipient,
        bool zeroForOne,
        int256 amountSpecified,
        uint160 sqrtPriceLimitX96,
        bytes calldata data
    ) external returns (int256 amount0, int256 amount1);
}

contract MevBotFortressUniV3Single {
    enum ExecState {
        Idle,
        FlashLoanActive,
        SwapActive,
        Settling
    }

    struct ExecContext {
        uint256 nonce;
        address tokenIn;
        address tokenOut;
        uint24 feeTier;
        address expectedPool;
    }

    address public immutable owner;
    address public immutable WETH;
    address public immutable UNISWAP_V3_FACTORY;
    bytes32 public immutable UNISWAP_V3_INIT_CODE_HASH;

    uint256 private constant MIN_SQRT_RATIO_PLUS_ONE = 4295128740;
    uint256 private constant MAX_SQRT_RATIO_MINUS_ONE = 1461446703485210103287273052203988822378723970341;

    ExecState private _state;
    ExecContext private _ctx;
    uint256 private _execNonce;
    uint256 private _activeNonce;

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

    modifier onlyOwner() {
        if (msg.sender != owner) revert Unauthorized();
        _;
    }

    modifier onlyInState(ExecState requiredState) {
        if (_state != requiredState) revert WrongExecutionState();
        _;
    }

    constructor(address weth, address uniswapFactory, bytes32 initCodeHash) {
        owner = msg.sender;
        WETH = weth;
        UNISWAP_V3_FACTORY = uniswapFactory;
        UNISWAP_V3_INIT_CODE_HASH = initCodeHash;
        _state = ExecState.Idle;
    }

    function state() external view returns (ExecState) {
        return _state;
    }

    function activeNonce() external view returns (uint256) {
        return _activeNonce;
    }

    function computePool(address tokenA, address tokenB, uint24 feeTier) public view returns (address pool) {
        (address token0, address token1) = _sort(tokenA, tokenB);
        bytes32 salt = keccak256(abi.encode(token0, token1, feeTier));
        pool = address(
            uint160(
                uint256(
                    keccak256(
                        abi.encodePacked(hex"ff", UNISWAP_V3_FACTORY, salt, UNISWAP_V3_INIT_CODE_HASH)
                    )
                )
            )
        );
    }

    function beginFlashLoanPhase() external onlyOwner onlyInState(ExecState.Idle) {
        _state = ExecState.FlashLoanActive;
    }

    function cancelFlashLoanPhase(address tokenA, address tokenB) external onlyOwner onlyInState(ExecState.FlashLoanActive) {
        _flushTokenAndEth(tokenA, tokenB);
        _state = ExecState.Idle;
    }

    function executeSingleSwapFromFlash(
        address tokenIn,
        address tokenOut,
        uint24 feeTier,
        uint256 amountIn,
        uint256 minAmountOut
    ) external onlyOwner onlyInState(ExecState.FlashLoanActive) returns (uint256 amountOut) {
        _execNonce++;
        _activeNonce = _execNonce;

        address expectedPool = computePool(tokenIn, tokenOut, feeTier);
        if (expectedPool.code.length == 0) revert InvalidPool();

        _ctx = ExecContext({
            nonce: _activeNonce,
            tokenIn: tokenIn,
            tokenOut: tokenOut,
            feeTier: feeTier,
            expectedPool: expectedPool
        });

        _state = ExecState.SwapActive;

        bool zeroForOne = _isToken0(tokenIn, tokenOut);
        uint160 sqrtPriceLimitX96 = zeroForOne
            ? uint160(MIN_SQRT_RATIO_PLUS_ONE)
            : uint160(MAX_SQRT_RATIO_MINUS_ONE);

        (int256 amount0, int256 amount1) = IUniswapV3PoolLike(expectedPool).swap(
            address(this),
            zeroForOne,
            int256(amountIn),
            sqrtPriceLimitX96,
            abi.encode(_activeNonce, tokenIn, tokenOut, feeTier)
        );

        if (zeroForOne) {
            amountOut = uint256(-amount1);
        } else {
            amountOut = uint256(-amount0);
        }

        if (amountOut < minAmountOut) revert SlippageTriggered();

        _state = ExecState.Settling;
    }

    function uniswapV3SwapCallback(
        int256 amount0Delta,
        int256 amount1Delta,
        bytes calldata data
    ) external onlyInState(ExecState.SwapActive) {
        (uint256 nonce, address tokenIn, address tokenOut, uint24 feeTier) = abi.decode(
            data,
            (uint256, address, address, uint24)
        );

        if (nonce != _activeNonce || nonce != _ctx.nonce) revert NonceMismatch();
        if (feeTier != _ctx.feeTier) revert InvalidFeeTier();

        (address token0, address token1) = _sort(tokenIn, tokenOut);
        (address expected0, address expected1) = _sort(_ctx.tokenIn, _ctx.tokenOut);
        if (token0 != expected0 || token1 != expected1) revert InvalidTokenPair();

        if (msg.sender != _ctx.expectedPool) revert InvalidPool();

        bool onePositive = (amount0Delta > 0 && amount1Delta < 0) || (amount1Delta > 0 && amount0Delta < 0);
        if (!onePositive) revert InvalidDeltas();

        address owedToken = amount0Delta > 0 ? token0 : token1;
        if (owedToken != _ctx.tokenIn) revert InvalidTokenPair();

        uint256 amountToPay = uint256(amount0Delta > 0 ? amount0Delta : amount1Delta);
        _safeTransferExact(_ctx.tokenIn, msg.sender, amountToPay);
    }

    function finalizeExecution() external onlyOwner onlyInState(ExecState.Settling) {
        _flushTokenAndEth(_ctx.tokenIn, _ctx.tokenOut);

        delete _ctx;
        _activeNonce = 0;
        _state = ExecState.Idle;
    }

    function _flushTokenAndEth(address tokenA, address tokenB) internal {
        if (tokenA != address(0)) {
            uint256 balA = IERC20Like(tokenA).balanceOf(address(this));
            if (balA > 0 && !IERC20Like(tokenA).transfer(owner, balA)) revert TransferFailed();
        }

        if (tokenB != address(0) && tokenB != tokenA) {
            uint256 balB = IERC20Like(tokenB).balanceOf(address(this));
            if (balB > 0 && !IERC20Like(tokenB).transfer(owner, balB)) revert TransferFailed();
        }

        uint256 wethBal = IERC20Like(WETH).balanceOf(address(this));
        if (wethBal > 0) {
            if (!IERC20Like(WETH).transfer(owner, wethBal)) revert TransferFailed();
        }

        uint256 ethBal = address(this).balance;
        if (ethBal > 0) {
            (bool okEth, ) = payable(owner).call{value: ethBal}("");
            if (!okEth) revert TransferFailed();
        }

        if (
            (tokenA != address(0) && IERC20Like(tokenA).balanceOf(address(this)) != 0) ||
            (tokenB != address(0) && tokenB != tokenA && IERC20Like(tokenB).balanceOf(address(this)) != 0) ||
            IERC20Like(WETH).balanceOf(address(this)) != 0 ||
            address(this).balance != 0
        ) {
            revert ResidualBalance();
        }
    }

    function _safeTransferExact(address token, address to, uint256 amount) internal {
        uint256 beforeBal = IERC20Like(token).balanceOf(address(this));
        bool ok = IERC20Like(token).transfer(to, amount);
        if (!ok) revert TransferFailed();
        uint256 afterBal = IERC20Like(token).balanceOf(address(this));

        if (afterBal > beforeBal) revert TransferFailed();
        uint256 debited = beforeBal - afterBal;
        if (debited > amount + 1) revert TransferFailed();
    }

    function _sort(address a, address b) internal pure returns (address, address) {
        return a < b ? (a, b) : (b, a);
    }

    function _isToken0(address tokenIn, address tokenOut) internal pure returns (bool) {
        (address token0, ) = _sort(tokenIn, tokenOut);
        return tokenIn == token0;
    }

    receive() external payable {}
}