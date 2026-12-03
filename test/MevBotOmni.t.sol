// SPDX-License-Identifier: MIT
pragma solidity ^0.8.20;

import "forge-std/Test.sol";
import "../contracts/MevBotOmni.sol";

contract MevBotOmniTest is Test {
    address owner = address(0xA11CE);
    address operator = address(0xB0B);
    address attacker = address(0xBAD);

    // minimal placeholder addresses for constructor (not used by these tests)
    address weth = address(0x1000000000000000000000000000000000000001);
    address balancerVault = address(0x2000000000000000000000000000000000000002);
    address aavePool = address(0x3000000000000000000000000000000000000003);
    address uniFactory = address(0x4000000000000000000000000000000000000004);
    bytes32 uniInitHash = bytes32(uint256(0x1234));
    address pancakeFactory = address(0x5000000000000000000000000000000000000005);
    bytes32 pancakeInitHash = bytes32(uint256(0x5678));

    MevBotOmni omni;

    function setUp() public {
        omni = new MevBotOmni(
            owner,
            operator,
            weth,
            balancerVault,
            aavePool,
            uniFactory,
            uniInitHash,
            pancakeFactory,
            pancakeInitHash
        );
    }

    function test_operatorCannotWithdrawTo() public {
        vm.deal(address(omni), 1 ether);
        vm.prank(operator);
        vm.expectRevert(MevBotOmni.Unauthorized.selector);
        omni.withdrawTo(address(0), operator, 0.1 ether);
    }

    function test_ownerCanWithdrawToMetamask() public {
        address metamask = address(0xCAFE);
        vm.deal(address(omni), 1 ether);
        uint256 beforeBal = metamask.balance;

        vm.prank(owner);
        omni.withdrawTo(address(0), metamask, 0.25 ether);

        assertEq(metamask.balance, beforeBal + 0.25 ether);
        assertEq(address(omni).balance, 0.75 ether);
    }
}

