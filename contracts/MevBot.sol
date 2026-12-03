// SPDX-License-Identifier: MIT
pragma solidity ^0.8.20;

/// @title MevBot - The Gearbox of our MEV Bot
/// @notice Handles atomic execution, flashloans, and arbitrage logic
/// @dev Highly optimized for gas efficiency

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

// Balancer Flash Loan Interface
interface IBalancerVault {
    function flashLoan(
        address recipient,
        address[] memory tokens,
        uint256[] memory amounts,
        bytes memory userData
    ) external;
}

contract MevBot {
    address public immutable owner;
    address public immutable WETH;
    address public immutable BALANCER_VAULT;

    // Errors for gas efficiency
    error Unauthorized();
    error TransferFailed();
    error BalanceMismatch();

    modifier onlyOwner() {
        if (msg.sender != owner) revert Unauthorized();
        _;
    }

    constructor(address _weth, address _balancerVault) {
        owner = msg.sender;
        WETH = _weth;
        BALANCER_VAULT = _balancerVault;
    }

    /// @notice Main entry point for executing arbitrage
    /// @dev Can be called directly or via Flashbots
    /// @param targets Array of target contract addresses (Pools, Routers)
    /// @param payloads Array of calldata for each target
    /// @param values Array of ETH values to send (usually 0)
    function execute(
        address[] calldata targets,
        bytes[] calldata payloads,
        uint256[] calldata values
    ) external payable onlyOwner {
        require(targets.length == payloads.length, "Length mismatch");
        
        for (uint256 i = 0; i < targets.length; i++) {
            (bool success, ) = targets[i].call{value: values[i]}(payloads[i]);
            require(success, "Tx failed");
        }
    }

    /// @notice Request a Flash Loan from Balancer
    /// @param tokens Tokens to borrow
    /// @param amounts Amounts to borrow
    /// @param userData Data to pass back to receiveFlashLoan (our arb logic)
    function requestFlashLoan(
        address[] calldata tokens,
        uint256[] calldata amounts,
        bytes calldata userData
    ) external onlyOwner {
        IBalancerVault(BALANCER_VAULT).flashLoan(
            address(this),
            tokens,
            amounts,
            userData
        );
    }

    /// @notice Callback function for Balancer Flash Loan
    /// @dev This is where the magic happens after we get the money
    function receiveFlashLoan(
        address[] memory tokens,
        uint256[] memory amounts,
        uint256[] memory feeAmounts,
        bytes memory userData
    ) external {
        require(msg.sender == BALANCER_VAULT, "Not Balancer");

        // Decode instructions from userData
        (address[] memory targets, bytes[] memory payloads, uint256[] memory values) = 
            abi.decode(userData, (address[], bytes[], uint256[]));

        // Execute the arbitrage strategy with the borrowed money
        for (uint256 i = 0; i < targets.length; i++) {
            (bool success, ) = targets[i].call{value: values[i]}(payloads[i]);
            require(success, "Arb failed");
        }

        // Repay the loan
        for (uint256 i = 0; i < tokens.length; i++) {
            uint256 amountToRepay = amounts[i] + feeAmounts[i];
            IERC20(tokens[i]).transfer(BALANCER_VAULT, amountToRepay);
        }
        
        // Check if we made profit (optional safety check)
        // require(IERC20(WETH).balanceOf(address(this)) > ...);
    }

    /// @notice Withdraw profit (ETH)
    function withdrawETH() external onlyOwner {
        uint256 balance = address(this).balance;
        if (balance > 0) {
            (bool success, ) = payable(owner).call{value: balance}("");
            if (!success) revert TransferFailed();
        }
    }

    /// @notice Withdraw profit (ERC20)
    function withdrawToken(address token) external onlyOwner {
        uint256 balance = IERC20(token).balanceOf(address(this));
        if (balance > 0) {
            bool success = IERC20(token).transfer(owner, balance);
            if (!success) revert TransferFailed();
        }
    }

    /// @notice Approve tokens for trading (setup step)
    function approveToken(address token, address spender, uint256 amount) external onlyOwner {
        IERC20(token).approve(spender, amount);
    }

    /// @notice Fallback to receive ETH
    receive() external payable {}
}
