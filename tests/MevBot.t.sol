// SPDX-License-Identifier: MIT
pragma solidity ^0.8.20;

import "forge-std/Test.sol";
import "../contracts/MevBot.sol";

contract MevBotTest is Test {
    MevBot public mevBot;
    address public owner = address(this);
    address public weth = 0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2;
    address public balancerVault = 0xBA12222222228d8Ba445958a75a0704d566BF2C8;
    
    // Uniswap V2 Router for testing
    address public uniswapRouter = 0x7a250d5630B4cF539739dF2C5dAcb4c659F2488D;
    
    function setUp() public {
        // Fork mainnet at latest block
        vm.createSelectFork(vm.envString("MAINNET_RPC_URL"));
        
        // Deploy MevBot
        mevBot = new MevBot(weth, balancerVault);
        
        // Fund contract with 10 ETH for testing
        vm.deal(address(mevBot), 10 ether);
    }
    
    function testOwnership() public {
        assertEq(mevBot.owner(), owner);
    }
    
    function testCannotExecuteAsNonOwner() public {
        address[] memory targets = new address[](1);
        bytes[] memory payloads = new bytes[](1);
        uint256[] memory values = new uint256[](1);
        
        // Try to execute as non-owner
        vm.prank(address(0xdead));
        vm.expectRevert();
        mevBot.execute(targets, payloads, values);
    }
    
    function testExecuteSimpleSwap() public {
        // This test simulates a simple swap execution
        address[] memory targets = new address[](1);
        bytes[] memory payloads = new bytes[](1);
        uint256[] memory values = new uint256[](1);
        
        targets[0] = uniswapRouter;
        
        // Encode a simple swap call (this is a placeholder)
        // In real test, we'd use actual Uniswap Router interface
        payloads[0] = abi.encodeWithSignature("swapExactETHForTokens(uint256,address[],address,uint256)", 0, new address[](0), address(this), block.timestamp);
        values[0] = 1 ether;
        
        // Execute (will revert because we didn't provide real swap data, but tests the flow)
        vm.expectRevert();
        mevBot.execute{value: 1 ether}(targets, payloads, values);
    }
    
    function testWithdrawETH() public {
        uint256 initialBalance = owner.balance;
        
        // Withdraw ETH from contract
        mevBot.withdrawETH();
        
        // Owner should have received the ETH
        assertGt(owner.balance, initialBalance);
    }
    
    function testCannotWithdrawAsNonOwner() public {
        vm.prank(address(0xdead));
        vm.expectRevert();
        mevBot.withdrawETH();
    }
    
    function testReceiveETH() public {
        uint256 initialBalance = address(mevBot).balance;
        
        // Send ETH to contract
        (bool success,) = address(mevBot).call{value: 1 ether}("");
        assertTrue(success);
        
        // Contract should have received the ETH
        assertEq(address(mevBot).balance, initialBalance + 1 ether);
    }
    
    // Add more sophisticated tests here:
    // - Flash loan callback
    // - Multi-step arbitrage
    // - Token approvals
    // - Edge cases and failure modes
}
