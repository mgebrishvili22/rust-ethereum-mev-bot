// SPDX-License-Identifier: MIT
pragma solidity ^0.8.20;

/// @title MevBotPro - The Ultimate Gearbox for MEV Bot MEV Bot
/// @notice Handles atomic execution, multi-protocol flash loans, and complex arbitrage
/// @dev Highly optimized for gas efficiency with support for all major protocols

interface IERC20 {
    function transfer(address to, uint256 amount) external returns (bool);
    function approve(address spender, uint256 amount) external returns (bool);
    function balanceOf(address account) external view returns (uint256);
    function transferFrom(address sender, address recipient, uint256 amount) external returns (bool);
    function allowance(address owner, address spender) external view returns (uint256);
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
    
    function flashLoanSimple(
        address receiverAddress,
        address asset,
        uint256 amount,
        bytes calldata params,
        uint16 referralCode
    ) external;
}

interface IUniswapV2Pair {
    function swap(uint256 amount0Out, uint256 amount1Out, address to, bytes calldata data) external;
    function getReserves() external view returns (uint112 reserve0, uint112 reserve1, uint32 blockTimestampLast);
    function token0() external view returns (address);
    function token1() external view returns (address);
}

interface IUniswapV3Pool {
    function swap(
        address recipient,
        bool zeroForOne,
        int256 amountSpecified,
        uint160 sqrtPriceLimitX96,
        bytes calldata data
    ) external returns (int256 amount0, int256 amount1);
}

interface IUniswapV3SwapCallback {
    function uniswapV3SwapCallback(
        int256 amount0Delta,
        int256 amount1Delta,
        bytes calldata data
    ) external;
}

contract MevBotPro is IUniswapV3SwapCallback {
    address public immutable owner;
    address public immutable WETH;
    address public immutable BALANCER_VAULT;
    address public immutable AAVE_V3_POOL;
    
    address public constant UNISWAP_V2_ROUTER = 0x7a250d5630B4cF539739dF2C5dAcb4c659F2488D;
    address public constant UNISWAP_V3_ROUTER = 0xE592427A0AEce92De3Edee1F18E0157C05861564;
    address public constant SUSHISWAP_ROUTER = 0xd9e1cE17f2641f24aE83637ab66a2cca9C378B9F;
    
    uint160 internal constant MIN_SQRT_RATIO = 4295128739;
    uint160 internal constant MAX_SQRT_RATIO = 1461446703485210103287273052203988822378723970342;
    
    error Unauthorized();
    error TransferFailed();
    error SwapFailed();
    error InvalidCallbackCaller();
    error FlashLoanRepaymentFailed();
    
    event ArbitrageExecuted(uint256 profit, uint256 gasUsed);
    event FlashLoanExecuted(address indexed token, uint256 amount, uint256 premium);
    event SandwichExecuted(bytes32 indexed victimTxHash, uint256 profit);
    event BribesPaid(address indexed miner, uint256 amount);
    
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
    
    constructor(address _weth, address _balancerVault, address _aaveV3Pool) {
        owner = msg.sender;
        WETH = _weth;
        BALANCER_VAULT = _balancerVault;
        AAVE_V3_POOL = _aaveV3Pool;
        IERC20(_weth).approve(UNISWAP_V2_ROUTER, type(uint256).max);
        IERC20(_weth).approve(UNISWAP_V3_ROUTER, type(uint256).max);
        IERC20(_weth).approve(SUSHISWAP_ROUTER, type(uint256).max);
    }
    
    function execute(
        address[] calldata targets,
        bytes[] calldata payloads,
        uint256[] calldata values
    ) external payable onlyOwner {
        uint256 startGas = gasleft();
        uint256 startBalance = address(this).balance;
        _executeMulticall(targets, payloads, values);
        emit ArbitrageExecuted(address(this).balance - startBalance, startGas - gasleft());
    }
    
    function executeWithBribe(
        address[] calldata targets,
        bytes[] calldata payloads,
        uint256[] calldata values,
        uint8 bribePercentage
    ) external payable onlyOwner {
        uint256 startBalance = address(this).balance;
        _executeMulticall(targets, payloads, values);
        uint256 profit = address(this).balance - startBalance;
        if (profit > 0 && bribePercentage > 0) {
            uint256 bribe = (profit * bribePercentage) / 100;
            _payBribe(bribe);
        }
    }
    
    function executeSandwich(
        address[] calldata frontrunTargets,
        bytes[] calldata frontrunPayloads,
        address[] calldata backrunTargets,
        bytes[] calldata backrunPayloads,
        bytes32 victimTxHash
    ) external payable onlyOwner {
        uint256 startBalance = address(this).balance;
        _executeMulticall(frontrunTargets, frontrunPayloads, new uint256[](frontrunTargets.length));
        _executeMulticall(backrunTargets, backrunPayloads, new uint256[](backrunTargets.length));
        emit SandwichExecuted(victimTxHash, address(this).balance - startBalance);
    }
    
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
    
    function requestAaveFlashLoanSimple(address asset, uint256 amount, bytes calldata params) external onlyOwner {
        IAavePool(AAVE_V3_POOL).flashLoanSimple(address(this), asset, amount, params, 0);
    }
    
    function receiveFlashLoan(
        address[] memory tokens,
        uint256[] memory amounts,
        uint256[] memory feeAmounts,
        bytes memory userData
    ) external onlyBalancer {
        (address[] memory targets, bytes[] memory payloads, uint256[] memory values) = 
            abi.decode(userData, (address[], bytes[], uint256[]));
        _executeMulticall(targets, payloads, values);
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
        (address[] memory targets, bytes[] memory payloads, uint256[] memory values) = 
            abi.decode(params, (address[], bytes[], uint256[]));
        _executeMulticall(targets, payloads, values);
        for (uint256 i = 0; i < assets.length; i++) {
            IERC20(assets[i]).approve(AAVE_V3_POOL, amounts[i] + premiums[i]);
            emit FlashLoanExecuted(assets[i], amounts[i], premiums[i]);
        }
        return true;
    }
    
    function uniswapV3SwapCallback(int256 amount0Delta, int256 amount1Delta, bytes calldata data) external override {
        address tokenToPay = abi.decode(data, (address));
        if (amount0Delta > 0) IERC20(tokenToPay).transfer(msg.sender, uint256(amount0Delta));
        else if (amount1Delta > 0) IERC20(tokenToPay).transfer(msg.sender, uint256(amount1Delta));
    }
    
    function swapV2(address pair, uint256 amount0Out, uint256 amount1Out, bytes calldata data) external onlyOwner {
        IUniswapV2Pair(pair).swap(amount0Out, amount1Out, address(this), data);
    }
    
    function swapV3(address pool, bool zeroForOne, int256 amountSpecified, address tokenIn) external onlyOwner returns (int256, int256) {
        uint160 sqrtPriceLimitX96 = zeroForOne ? MIN_SQRT_RATIO + 1 : MAX_SQRT_RATIO - 1;
        return IUniswapV3Pool(pool).swap(address(this), zeroForOne, amountSpecified, sqrtPriceLimitX96, abi.encode(tokenIn));
    }
    
    function _executeMulticall(address[] memory targets, bytes[] memory payloads, uint256[] memory values) internal {
        for (uint256 i = 0; i < targets.length; i++) {
            (bool success, ) = targets[i].call{value: values[i]}(payloads[i]);
            if (!success) revert SwapFailed();
        }
    }
    
    function _payBribe(uint256 amount) internal {
        (bool success, ) = payable(block.coinbase).call{value: amount}("");
        if (success) emit BribesPaid(block.coinbase, amount);
    }
    
    function wrapETH() external payable { IWETH(WETH).deposit{value: msg.value}(); }
    function unwrapWETH(uint256 amount) external onlyOwner { IWETH(WETH).withdraw(amount); }
    
    function withdrawETH() external onlyOwner {
        uint256 balance = address(this).balance;
        if (balance > 0) {
            (bool success, ) = payable(owner).call{value: balance}("");
            if (!success) revert TransferFailed();
        }
    }
    
    function withdrawToken(address token) external onlyOwner {
        uint256 balance = IERC20(token).balanceOf(address(this));
        if (balance > 0) if (!IERC20(token).transfer(owner, balance)) revert TransferFailed();
    }
    
    function withdrawTokens(address[] calldata tokens) external onlyOwner {
        for (uint256 i = 0; i < tokens.length; i++) {
            uint256 balance = IERC20(tokens[i]).balanceOf(address(this));
            if (balance > 0) IERC20(tokens[i]).transfer(owner, balance);
        }
    }
    
    function approveToken(address token, address spender, uint256 amount) external onlyOwner {
        IERC20(token).approve(spender, amount);
    }
    
    function batchApprove(address[] calldata tokens, address[] calldata spenders, uint256[] calldata amounts) external onlyOwner {
        for (uint256 i = 0; i < tokens.length; i++) IERC20(tokens[i]).approve(spenders[i], amounts[i]);
    }
    
    function approveForAllRouters(address token) external onlyOwner {
        IERC20(token).approve(UNISWAP_V2_ROUTER, type(uint256).max);
        IERC20(token).approve(UNISWAP_V3_ROUTER, type(uint256).max);
        IERC20(token).approve(SUSHISWAP_ROUTER, type(uint256).max);
    }
    
    function rescueTokens(address token, address to, uint256 amount) external onlyOwner {
        IERC20(token).transfer(to, amount);
    }
    
    receive() external payable {}
    fallback() external payable {}
}
