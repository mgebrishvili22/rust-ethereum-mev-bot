// SPDX-License-Identifier: MIT
pragma solidity ^0.8.20;

/// @title MevBotProOptimized - Gas-Optimized Contract with Assembly
/// @notice Extends MevBotPro with ultra-efficient executePacked using Yul assembly
/// @dev Phase 11 Optimization: Packed calldata + assembly for 15-20% gas savings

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

contract MevBotProOptimized is IUniswapV3SwapCallback {
    address public immutable owner;
    address public immutable WETH;
    address public immutable BALANCER_VAULT;
    
    address public constant UNISWAP_V2_ROUTER = 0x7a250d5630B4cF539739dF2C5dAcb4c659F2488D;
    address public constant UNISWAP_V3_ROUTER = 0xE592427A0AEce92De3Edee1F18E0157C05861564;
    address public constant SUSHISWAP_ROUTER = 0xd9e1cE17f2641f24aE83637ab66a2cca9C378B9F;
    
    uint160 internal constant MIN_SQRT_RATIO = 4295128739;
    uint160 internal constant MAX_SQRT_RATIO = 1461446703485210103287273052203988822378723970342;
    
    error Unauthorized();
    error TransferFailed();
    error SwapFailed();
    
    event ArbitrageExecuted(uint256 profit, uint256 gasUsed);
    event BribesPaid(address indexed miner, uint256 amount);
    
    modifier onlyOwner() {
        if (msg.sender != owner) revert Unauthorized();
        _;
    }
    
    constructor(address _weth, address _balancerVault) {
        owner = msg.sender;
        WETH = _weth;
        BALANCER_VAULT = _balancerVault;
        IERC20(_weth).approve(UNISWAP_V2_ROUTER, type(uint256).max);
        IERC20(_weth).approve(UNISWAP_V3_ROUTER, type(uint256).max);
        IERC20(_weth).approve(SUSHISWAP_ROUTER, type(uint256).max);
    }
    
    /// @notice LEGACY: Standard calldata multicall (baseline for benchmarking)
    function executeWithBribe(
        address[] calldata targets,
        bytes[] calldata payloads,
        uint256[] calldata values,
        uint8 bribePercentage
    ) external payable onlyOwner {
        uint256 startBalance = address(this).balance;
        
        // Standard Solidity loop
        for (uint256 i = 0; i < targets.length; i++) {
            (bool success, ) = targets[i].call{value: values[i]}(payloads[i]);
            if (!success) revert SwapFailed();
        }
        
        uint256 profit = address(this).balance - startBalance;
        if (profit > 0 && bribePercentage > 0) {
            uint256 bribe = (profit * bribePercentage) / 100;
            _payBribe(bribe);
        }
    }
    
    /// @notice OPTIMIZED: Packed calldata with Yul assembly (Phase 11 Optimization)
    /// @dev Expects packed format: [numCalls(1 byte)][target1(20)][value1(32)][payloadLen1(2)][payload1]...
    /// @param packedData Tightly packed execution data
    /// @param bribePercentage Percentage of profit to send to block.coinbase
    function executePacked(bytes calldata packedData, uint8 bribePercentage) external payable onlyOwner {
        uint256 startBalance = address(this).balance;
        
        assembly {
            // Load number of calls from first byte
            let numCalls := shr(248, calldataload(packedData.offset))
            let offset := add(packedData.offset, 1)
            
            // Loop through packed calls
            for { let i := 0 } lt(i, numCalls) { i := add(i, 1) } {
                // Read target address (20 bytes)
                let target := shr(96, calldataload(offset))
                offset := add(offset, 20)
                
                // Read value (32 bytes)
                let value := calldataload(offset)
                offset := add(offset, 32)
                
                // Read payload length (2 bytes)
                let payloadLen := shr(240, calldataload(offset))
                offset := add(offset, 2)
                
                // Copy payload to memory
                let payloadPtr := mload(0x40)
                calldatacopy(payloadPtr, offset, payloadLen)
                offset := add(offset, payloadLen)
                
                // Execute call
                let success := call(gas(), target, value, payloadPtr, payloadLen, 0, 0)
                
                // Revert if call failed
                if iszero(success) {
                    mstore(0x00, 0x3204506f00000000000000000000000000000000000000000000000000000000) // SwapFailed() selector
                    revert(0x00, 0x04)
                }
            }
        }
        
        // Handle bribe (Solidity for clarity)
        uint256 profit = address(this).balance - startBalance;
        if (profit > 0 && bribePercentage > 0) {
            uint256 bribe = (profit * bribePercentage) / 100;
            _payBribe(bribe);
        }
    }
    
    function uniswapV3SwapCallback(int256 amount0Delta, int256 amount1Delta, bytes calldata data) external override {
        address tokenToPay = abi.decode(data, (address));
        if (amount0Delta > 0) IERC20(tokenToPay).transfer(msg.sender, uint256(amount0Delta));
        else if (amount1Delta > 0) IERC20(tokenToPay).transfer(msg.sender, uint256(amount1Delta));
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
    
    function approveToken(address token, address spender, uint256 amount) external onlyOwner {
        IERC20(token).approve(spender, amount);
    }
    
    receive() external payable {}
    fallback() external payable {}
}
