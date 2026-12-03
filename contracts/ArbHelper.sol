// SPDX-License-Identifier: MIT
pragma solidity ^0.8.24;

interface IUniswapV2Pair {
    function token0() external view returns (address);
    function token1() external view returns (address);
    function getReserves() external view returns (uint112, uint112, uint32);
    function swap(uint256 amount0Out, uint256 amount1Out, address to, bytes calldata data) external;
}
interface IUniswapV3Pool {
    function swap(address recipient, bool zeroForOne, int256 amountSpecified, uint160 sqrtPriceLimitX96, bytes calldata data) external returns (int256, int256);
    function token0() external view returns (address);
    function token1() external view returns (address);
    function fee() external view returns (uint24);
}

/// @title ArbHelper - On-chain V2/V3 swap helper for MEV bot
/// @notice Uses safe transfer for non-standard ERC20s (USDT, etc.)
contract ArbHelper {
    address public immutable owner;
    address public executor;

    address private activeV3Pool;
    address private expectedToken0;
    address private expectedToken1;
    uint24 private expectedFee;
    bool private expectedZeroForOne;
    bool private v3SwapActive;
    bool private v3CallbackSeen;

    constructor() {
        owner = msg.sender;
        executor = msg.sender;
    }

    modifier onlyAuthorizedCaller() {
        require(msg.sender == owner || msg.sender == executor, "NA");
        _;
    }

    /// @notice Set the executor contract allowed to operate this helper.
    /// @dev The deployer remains authorized to recover tokens and change this address.
    function setExecutor(address newExecutor) external {
        require(msg.sender == owner, "not owner");
        require(newExecutor != address(0), "ZE");
        executor = newExecutor;
    }

    /// @notice Safe ERC20 transfer that handles non-standard tokens (no return value)
    function _safeTransfer(address token, address to, uint256 amount) internal {
        (bool success, bytes memory returnData) = token.call(
            abi.encodeWithSelector(0xa9059cbb, to, amount)
        );
        require(success && (returnData.length == 0 || abi.decode(returnData, (bool))), "ST");
    }

    /// @notice Safe balanceOf
    function _balanceOf(address token) internal view returns (uint256) {
        return _balanceOfAt(token, address(this));
    }

    /// @notice Safe balanceOf for an arbitrary account
    function _balanceOfAt(address token, address account) internal view returns (uint256) {
        (bool success, bytes memory data) = token.staticcall(
            abi.encodeWithSelector(0x70a08231, account)
        );
        require(success && data.length >= 32, "BF");
        return abi.decode(data, (uint256));
    }

    /// @notice V2 swap using ALL of this contract's tokenIn balance
    function v2SwapAllBalance(address tokenIn, address pair, address to) external onlyAuthorizedCaller {
        uint256 bal = _balanceOf(tokenIn);
        if (bal == 0) return;
        (uint112 r0, uint112 r1, ) = IUniswapV2Pair(pair).getReserves();
        address pairToken0 = IUniswapV2Pair(pair).token0();
        bool isToken0 = tokenIn == pairToken0;
        require(isToken0 || tokenIn == IUniswapV2Pair(pair).token1(), "TK");
        (uint256 rIn, uint256 rOut) = isToken0 ? (uint256(r0), uint256(r1)) : (uint256(r1), uint256(r0));
        uint256 pairBalanceBefore = _balanceOfAt(tokenIn, pair);
        _safeTransfer(tokenIn, pair, bal);
        uint256 pairBalanceAfter = _balanceOfAt(tokenIn, pair);
        require(pairBalanceAfter > pairBalanceBefore, "IN");
        // Use the pair's actual received delta. This supports fee-on-transfer
        // tokens such as H3X, where the pair receives less than `bal`.
        uint256 actualAmountIn = pairBalanceAfter - pairBalanceBefore;
        uint256 amtInWithFee = actualAmountIn * 997;
        uint256 amountOut = (amtInWithFee * rOut) / (rIn * 1000 + amtInWithFee);
        (uint256 a0, uint256 a1) = isToken0 ? (uint256(0), amountOut) : (amountOut, uint256(0));
        IUniswapV2Pair(pair).swap(a0, a1, to, new bytes(0));
    }

    /// @notice V3 swap using ALL of this contract's tokenIn balance
    function v3SwapAllBalance(
        address pool, address tokenIn, bool zeroForOne, uint160 sqrtPriceLimit,
        address tokenA, address tokenB, uint24 fee, address to
    ) external onlyAuthorizedCaller {
        require(!v3SwapActive, "RE");
        IUniswapV3Pool v3Pool = IUniswapV3Pool(pool);
        address poolToken0 = v3Pool.token0();
        address poolToken1 = v3Pool.token1();
        require(tokenA == poolToken0 && tokenB == poolToken1 && fee == v3Pool.fee(), "POOL");
        require(
            (zeroForOne && tokenIn == poolToken0) || (!zeroForOne && tokenIn == poolToken1),
            "DIR"
        );
        uint256 bal = _balanceOf(tokenIn);
        if (bal == 0) return;
        bytes memory cbData = abi.encode(tokenA, tokenB, fee);
        // Uniswap V3 uses a negative amountSpecified for exact-input swaps.
        // A positive value requests an exact output of `bal` units, which can
        // make the helper spend the wrong amount (and often revert) on a route.
        require(bal <= uint256(type(int256).max), "AMT");
        activeV3Pool = pool;
        expectedToken0 = tokenA;
        expectedToken1 = tokenB;
        expectedFee = fee;
        expectedZeroForOne = zeroForOne;
        v3SwapActive = true;
        v3CallbackSeen = false;
        // forge-lint: disable-next-line(unsafe-typecast) -- checked against int256.max above.
        v3Pool.swap(to, zeroForOne, -int256(bal), sqrtPriceLimit, cbData);
        require(v3CallbackSeen, "NC");
        v3SwapActive = false;
        activeV3Pool = address(0);
        expectedToken0 = address(0);
        expectedToken1 = address(0);
        expectedFee = 0;
    }

    /// @notice Uniswap V3 callback - transfers requested tokens to pool
    function uniswapV3SwapCallback(int256 amount0Delta, int256 amount1Delta, bytes calldata data) external {
        require(v3SwapActive && msg.sender == activeV3Pool && !v3CallbackSeen, "CB");
        (address token0, address token1, uint24 callbackFee) = abi.decode(data, (address, address, uint24));
        require(
            token0 == expectedToken0 && token1 == expectedToken1 && callbackFee == expectedFee,
            "POOL"
        );
        v3CallbackSeen = true;
        if (amount0Delta > 0) {
            require(expectedZeroForOne && amount1Delta <= 0, "DL");
            // forge-lint: disable-next-line(unsafe-typecast) -- guarded as strictly positive.
            _safeTransfer(token0, msg.sender, uint256(amount0Delta));
        }
        if (amount1Delta > 0) {
            require(!expectedZeroForOne && amount0Delta <= 0, "DL");
            // forge-lint: disable-next-line(unsafe-typecast) -- guarded as strictly positive.
            _safeTransfer(token1, msg.sender, uint256(amount1Delta));
        }
        require(amount0Delta > 0 || amount1Delta > 0, "DL");
    }

    /// @notice Rescue stuck tokens (owner only)
    function rescue(address token) external {
        require(msg.sender == owner, "not owner");
        uint256 bal = _balanceOf(token);
        if (bal > 0) _safeTransfer(token, owner, bal);
    }

    receive() external payable {}
}
