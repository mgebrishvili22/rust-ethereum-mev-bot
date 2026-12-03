// SPDX-License-Identifier: MIT
pragma solidity ^0.8.20;

/// @title MevBotUltra - The Ultimate MEV Contract
/// @notice Combines Pro features (flash loans, callbacks) with Optimized speed (Yul assembly)
/// @dev Safety V2: CREATE2 Uniswap V3 callback verification + ETH/WETH profit accounting + USDT-safe approvals

interface IERC20 {
    function transfer(address to, uint256 amount) external returns (bool);
    function approve(address spender, uint256 amount) external returns (bool);
    function balanceOf(address account) external view returns (uint256);
    function transferFrom(address sender, address recipient, uint256 amount) external returns (bool);
}

interface IWETH is IERC20 {
    function deposit() external payable;
    function withdraw(uint256) external;
}

interface IBalancerVault {
    function flashLoan(
        address recipient,
        address[] memory tokens,
        uint256[] memory amounts,
        bytes memory userData
    ) external;
}

interface IAavePool {
    function flashLoan(
        address receiverAddress,
        address[] calldata assets,
        uint256[] calldata amounts,
        uint256[] calldata interestRateModes,
        address onBehalfOf,
        bytes calldata params,
        uint16 referralCode
    ) external;
}

interface IUniswapV3SwapCallback {
    function uniswapV3SwapCallback(int256 amount0Delta, int256 amount1Delta, bytes calldata data) external;
}

interface IUniswapV4PoolManager {
    function lock(bytes calldata data) external returns (bytes memory);
    function take(address token, address to, uint256 amount) external;
    function settle(address token) external returns (uint256);
}

contract MevBotUltra is IUniswapV3SwapCallback {
    // ============================================================================
    // IMMUTABLES & CONSTANTS
    // ============================================================================

    address public immutable owner;
    address public immutable WETH;
    address public immutable BALANCER_VAULT;
    address public immutable AAVE_V3_POOL;

    address public constant UNISWAP_V2_ROUTER = 0x7a250d5630B4cF539739dF2C5dAcb4c659F2488D;
    address public constant UNISWAP_V3_ROUTER = 0xE592427A0AEce92De3Edee1F18E0157C05861564;
    address public constant SUSHISWAP_ROUTER = 0xd9e1cE17f2641f24aE83637ab66a2cca9C378B9F;
    address public constant UNISWAP_V4_POOL_MANAGER = YOUR_BUNDLE_SIGNER_KEY; // Update when deployed

    // Uniswap V3 deterministic pool verification (CREATE2)
    address public constant UNISWAP_V3_FACTORY = 0x1F98431c8aD98523631AE4a59f267346ea31F984;
    bytes32 public constant UNISWAP_V3_POOL_INIT_CODE_HASH = 0xe34f199b19b2b4f47f68442619d555527d244f78a3297ea89325f843f87b8b54;

    uint160 internal constant MIN_SQRT_RATIO = 4295128739;
    uint160 internal constant MAX_SQRT_RATIO = 1461446703485210103287273052203988822378723970342;

    // ============================================================================
    // ERRORS
    // ============================================================================

    error Unauthorized();
    error TransferFailed();
    error SwapFailed();
    error InvalidCallbackCaller();
    error FlashLoanRepaymentFailed();

    // ============================================================================
    // EVENTS
    // ============================================================================

    event ArbitrageExecuted(uint256 profit, uint256 gasUsed);
    event FlashLoanExecuted(address indexed token, uint256 amount, uint256 premium);
    event BribesPaid(address indexed miner, uint256 amount);
    event ProfitCheckPassed(uint256 profit, uint256 minRequired);

    // ============================================================================
    // MODIFIERS
    // ============================================================================

    modifier onlyOwner() {
        if (msg.sender != owner) revert Unauthorized();
        _;
    }

    modifier onlyBalancer() {
        if (msg.sender != BALANCER_VAULT) revert InvalidCallbackCaller();
        _;
    }

    modifier onlyAave() {
        if (msg.sender != AAVE_V3_POOL) revert InvalidCallbackCaller();
        _;
    }

    // ============================================================================
    // CONSTRUCTOR
    // ============================================================================

    constructor(address _weth, address _balancerVault, address _aaveV3Pool) {
        owner = msg.sender;
        WETH = _weth;
        BALANCER_VAULT = _balancerVault;
        AAVE_V3_POOL = _aaveV3Pool;

        // Approve all routers for WETH (USDT-safe approve pattern: 0 -> MAX)
        _safeApproveMax(_weth, UNISWAP_V2_ROUTER);
        _safeApproveMax(_weth, UNISWAP_V3_ROUTER);
        _safeApproveMax(_weth, SUSHISWAP_ROUTER);
    }

    // ============================================================================
    // SAFETY V2 HELPERS
    // ============================================================================

    function _safeApprove(address token, address spender, uint256 amount) internal {
        (bool ok, bytes memory data) = token.call(abi.encodeWithSelector(IERC20.approve.selector, spender, amount));
        if (!ok || (data.length != 0 && !abi.decode(data, (bool)))) revert TransferFailed();
    }

    function _safeApproveMax(address token, address spender) internal {
        _safeApprove(token, spender, 0);
        _safeApprove(token, spender, type(uint256).max);
    }

    function _computeV3PoolAddress(address tokenA, address tokenB, uint24 fee) internal pure returns (address pool) {
        (address token0, address token1) = tokenA < tokenB ? (tokenA, tokenB) : (tokenB, tokenA);
        bytes32 salt = keccak256(abi.encode(token0, token1, fee));
        pool = address(uint160(uint256(keccak256(abi.encodePacked(hex"ff", UNISWAP_V3_FACTORY, salt, UNISWAP_V3_POOL_INIT_CODE_HASH)))));
    }

    function verifyCallback(address tokenA, address tokenB, uint24 fee) internal view returns (address pool) {
        pool = _computeV3PoolAddress(tokenA, tokenB, fee);
        if (msg.sender != pool) revert InvalidCallbackCaller();
    }

    function _totalEthWeth() internal view returns (uint256) {
        return address(this).balance + IERC20(WETH).balanceOf(address(this));
    }

    // ============================================================================
    // ULTRA EXECUTION (packed calldata + Yul)
    // ============================================================================

    /// @notice Ultra-fast packed execution with profit check + bribe
    /// @dev Packed format: [numCalls(1)][target(20)][value(32)][payloadLen(2)][payload]...
    function executeUltra(
        bytes calldata packedCalls,
        uint256 minProfit,
        uint8 bribePercentage
    ) external payable onlyOwner {
        uint256 startGas = gasleft();
        uint256 startTotal = _totalEthWeth();

        assembly {
            let numCalls := shr(248, calldataload(packedCalls.offset))
            let offset := add(packedCalls.offset, 1)
            let end := add(packedCalls.offset, packedCalls.length)

            for { let i := 0 } lt(i, numCalls) { i := add(i, 1) } {
                // Ensure enough bytes for fixed header
                if gt(add(offset, 54), end) {
                    revert(0, 0)
                }

                // target (20)
                let target := shr(96, calldataload(offset))
                offset := add(offset, 20)

                // value (32)
                let value := calldataload(offset)
                offset := add(offset, 32)

                // payloadLen (2)
                let payloadLen := shr(240, calldataload(offset))
                offset := add(offset, 2)

                if gt(add(offset, payloadLen), end) {
                    revert(0, 0)
                }

                // Copy payload to memory
                let payloadPtr := mload(0x40)
                calldatacopy(payloadPtr, offset, payloadLen)
                offset := add(offset, payloadLen)

                // Execute
                let success := call(gas(), target, value, payloadPtr, payloadLen, 0, 0)
                if iszero(success) {
                    mstore(0x00, 0x3204506f00000000000000000000000000000000000000000000000000000000) // SwapFailed()
                    revert(0x00, 0x04)
                }

                // Advance free memory pointer (word-aligned)
                mstore(0x40, and(add(add(payloadPtr, payloadLen), 31), not(31)))
            }
        }

        uint256 endTotal = _totalEthWeth();
        if (endTotal < startTotal) revert SwapFailed();

        uint256 profit = endTotal - startTotal;
        uint256 bribe = 0;

        if (profit > 0 && bribePercentage > 0) {
            if (bribePercentage > 100) revert Unauthorized();
            bribe = (profit * bribePercentage) / 100;
        }

        // Treat minProfit as NET after bribe
        uint256 netProfit = profit - bribe;
        require(netProfit >= minProfit, "Profit Fail");

        if (bribe > 0) _payBribe(bribe);

        emit ProfitCheckPassed(netProfit, minProfit);
        emit ArbitrageExecuted(netProfit, startGas - gasleft());
    }

    /// @notice Legacy array-based execution (kept for compatibility)
    function executeWithBribe(
        address[] calldata targets,
        bytes[] calldata payloads,
        uint256[] calldata values,
        uint8 bribePercentage
    ) external payable onlyOwner {
        uint256 startTotal = _totalEthWeth();

        for (uint256 i = 0; i < targets.length; i++) {
            (bool success, ) = targets[i].call{value: values[i]}(payloads[i]);
            if (!success) revert SwapFailed();
        }

        uint256 endTotal = _totalEthWeth();
        if (endTotal < startTotal) revert SwapFailed();
        uint256 profit = endTotal - startTotal;

        if (profit > 0 && bribePercentage > 0) {
            if (bribePercentage > 100) revert Unauthorized();
            uint256 bribe = (profit * bribePercentage) / 100;
            _payBribe(bribe);
        }
    }

    // ============================================================================
    // FLASH LOANS
    // ============================================================================

    function requestBalancerFlashLoan(
        address[] calldata tokens,
        uint256[] calldata amounts,
        bytes calldata userData
    ) external onlyOwner {
        IBalancerVault(BALANCER_VAULT).flashLoan(address(this), tokens, amounts, userData);
    }

    function requestAaveFlashLoan(
        address[] calldata assets,
        uint256[] calldata amounts,
        bytes calldata params
    ) external onlyOwner {
        uint256[] memory modes = new uint256[](assets.length);
        IAavePool(AAVE_V3_POOL).flashLoan(address(this), assets, amounts, modes, address(this), params, 0);
    }

    function receiveFlashLoan(
        address[] memory tokens,
        uint256[] memory amounts,
        uint256[] memory feeAmounts,
        bytes memory userData
    ) external onlyBalancer {
        (address[] memory targets, bytes[] memory payloads, uint256[] memory values, uint256 minProfit) =
            abi.decode(userData, (address[], bytes[], uint256[], uint256));

        uint256 startTotal = _totalEthWeth();

        for (uint256 i = 0; i < targets.length; i++) {
            (bool success, ) = targets[i].call{value: values[i]}(payloads[i]);
            if (!success) revert SwapFailed();
        }

        uint256 endTotal = _totalEthWeth();
        if (endTotal < startTotal) revert SwapFailed();
        uint256 profit = endTotal - startTotal;
        require(profit >= minProfit, "Profit Fail");

        for (uint256 i = 0; i < tokens.length; i++) {
            uint256 amountToRepay = amounts[i] + feeAmounts[i];
            if (!IERC20(tokens[i]).transfer(BALANCER_VAULT, amountToRepay)) revert FlashLoanRepaymentFailed();
            emit FlashLoanExecuted(tokens[i], amounts[i], feeAmounts[i]);
        }
    }

    function executeOperation(
        address[] calldata assets,
        uint256[] calldata amounts,
        uint256[] calldata premiums,
        address initiator,
        bytes calldata params
    ) external onlyAave returns (bool) {
        if (initiator != address(this)) revert Unauthorized();

        (address[] memory targets, bytes[] memory payloads, uint256[] memory values, uint256 minProfit) =
            abi.decode(params, (address[], bytes[], uint256[], uint256));

        uint256 startTotal = _totalEthWeth();

        for (uint256 i = 0; i < targets.length; i++) {
            (bool success, ) = targets[i].call{value: values[i]}(payloads[i]);
            if (!success) revert SwapFailed();
        }

        uint256 endTotal = _totalEthWeth();
        if (endTotal < startTotal) revert SwapFailed();
        uint256 profit = endTotal - startTotal;
        require(profit >= minProfit, "Profit Fail");

        for (uint256 i = 0; i < assets.length; i++) {
            _safeApprove(assets[i], AAVE_V3_POOL, 0);
            _safeApprove(assets[i], AAVE_V3_POOL, amounts[i] + premiums[i]);
            emit FlashLoanExecuted(assets[i], amounts[i], premiums[i]);
        }

        return true;
    }


    // ============================================================================
    // UNISWAP V3 CALLBACKS (Safety V2)
    // ============================================================================

    /// @dev Callback invoked by the canonical Uniswap V3 pool (verified via CREATE2)
    function uniswapV3SwapCallback(int256 amount0Delta, int256 amount1Delta, bytes calldata data) external override {
        (address token0, address token1, uint24 fee) = abi.decode(data, (address, address, uint24));
        verifyCallback(token0, token1, fee);

        if (amount0Delta > 0) {
            if (!IERC20(token0).transfer(msg.sender, uint256(amount0Delta))) revert TransferFailed();
            return;
        }

        if (amount1Delta > 0) {
            if (!IERC20(token1).transfer(msg.sender, uint256(amount1Delta))) revert TransferFailed();
            return;
        }
    }

    /// @dev Optional: Uniswap V3 flash callback (also CREATE2-verified)
    function uniswapV3FlashCallback(uint256 fee0, uint256 fee1, bytes calldata data) external {
        (address token0, address token1, uint24 fee, uint256 amount0, uint256 amount1) =
            abi.decode(data, (address, address, uint24, uint256, uint256));
        verifyCallback(token0, token1, fee);

        if (amount0 > 0) {
            uint256 repay0 = amount0 + fee0;
            if (!IERC20(token0).transfer(msg.sender, repay0)) revert TransferFailed();
        }
        if (amount1 > 0) {
            uint256 repay1 = amount1 + fee1;
            if (!IERC20(token1).transfer(msg.sender, repay1)) revert TransferFailed();
        }
    }

    // ============================================================================
    // UNISWAP V4 (LOCK CALLBACK)
    // ============================================================================

    function lockAcquired(bytes calldata data) external returns (bytes memory) {
        if (msg.sender != UNISWAP_V4_POOL_MANAGER) revert InvalidCallbackCaller();
        (address[] memory targets, bytes[] memory payloads, uint256[] memory values) =
            abi.decode(data, (address[], bytes[], uint256[]));
        for (uint256 i = 0; i < targets.length; i++) {
            (bool success, ) = targets[i].call{value: values[i]}(payloads[i]);
            if (!success) revert SwapFailed();
        }
        return bytes("");
    }

    // ============================================================================
    // INTERNALS
    // ============================================================================

    function _payBribe(uint256 amount) internal {
        if (amount == 0) return;

        uint256 ethBal = address(this).balance;
        if (ethBal < amount) {
            uint256 deficit = amount - ethBal;
            uint256 wethBal = IERC20(WETH).balanceOf(address(this));
            if (wethBal < deficit) revert TransferFailed();
            IWETH(WETH).withdraw(deficit);
        }

        (bool success, ) = payable(block.coinbase).call{value: amount}("");
        if (success) emit BribesPaid(block.coinbase, amount);
    }

    // ============================================================================
    // ADMIN / UTILS
    // ============================================================================

    function wrapETH() external payable {
        IWETH(WETH).deposit{value: msg.value}();
    }

    function unwrapWETH(uint256 amount) external onlyOwner {
        IWETH(WETH).withdraw(amount);
    }

    function withdrawETH() external onlyOwner {
        uint256 balance = address(this).balance;
        if (balance == 0) return;
        (bool success, ) = payable(owner).call{value: balance}("");
        if (!success) revert TransferFailed();
    }

    function withdrawToken(address token) external onlyOwner {
        uint256 balance = IERC20(token).balanceOf(address(this));
        if (balance == 0) return;
        if (!IERC20(token).transfer(owner, balance)) revert TransferFailed();
    }

    function withdrawTokens(address[] calldata tokens) external onlyOwner {
        for (uint256 i = 0; i < tokens.length; i++) {
            uint256 balance = IERC20(tokens[i]).balanceOf(address(this));
            if (balance == 0) continue;
            IERC20(tokens[i]).transfer(owner, balance);
        }
    }

    function approveToken(address token, address spender, uint256 amount) external onlyOwner {
        _safeApprove(token, spender, 0);
        _safeApprove(token, spender, amount);
    }

    function approveForAllRouters(address token) external onlyOwner {
        _safeApproveMax(token, UNISWAP_V2_ROUTER);
        _safeApproveMax(token, UNISWAP_V3_ROUTER);
        _safeApproveMax(token, SUSHISWAP_ROUTER);
    }

    function rescueTokens(address token, address to, uint256 amount) external onlyOwner {
        if (!IERC20(token).transfer(to, amount)) revert TransferFailed();
    }

    receive() external payable {}
    fallback() external payable {}
}
