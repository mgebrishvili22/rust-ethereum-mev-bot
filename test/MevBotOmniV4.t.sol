// SPDX-License-Identifier: MIT
pragma solidity ^0.8.20;

import "forge-std/Test.sol";
import "../contracts/MevBotOmni.sol";

contract MockERC20 {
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

    function approve(address, uint256) external pure returns (bool) {
        return true;
    }
}

contract MockPoolManager {
    function unlock(bytes calldata data) external returns (bytes memory) {
        (bool ok, bytes memory ret) = msg.sender.call(
            abi.encodeWithSignature("unlockCallback(bytes)", data)
        );
        require(ok, "unlockCallback failed");
        return ret;
    }
}

contract MevBotOmniV4Test is Test {
    address owner = address(0xA11CE);
    address operator = address(0xB0B);

    address balancerVault = address(0x2000000000000000000000000000000000000002);
    address aavePool = address(0x3000000000000000000000000000000000000003);
    address uniFactory = address(0x4000000000000000000000000000000000000004);
    bytes32 uniInitHash = bytes32(uint256(0x1234));
    address pancakeFactory = address(0x5000000000000000000000000000000000000005);
    bytes32 pancakeInitHash = bytes32(uint256(0x5678));

    MevBotOmni omni;
    MockERC20 weth;

    function setUp() public {
        weth = new MockERC20();

        omni = new MevBotOmni(
            owner,
            operator,
            address(weth),
            balancerVault,
            aavePool,
            uniFactory,
            uniInitHash,
            pancakeFactory,
            pancakeInitHash
        );

        MockPoolManager m = new MockPoolManager();
        vm.etch(address(0x000000000004444c5dc75cB358380D2e3dE08A90), address(m).code);
    }

    function test_unlockCallback_revertsIfNotPoolManager() public {
        vm.prank(address(0xBAD));
        vm.expectRevert();
        omni.unlockCallback(hex"00");
    }

    function test_executeV4_happyPath_zeroCalls() public {
        vm.prank(operator);
        omni.executeV4(hex"00", 0, 0);
        assertEq(address(omni).balance, 0);
    }
}