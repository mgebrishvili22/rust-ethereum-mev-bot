// SPDX-License-Identifier: MIT
pragma solidity ^0.8.20;

import "forge-std/Test.sol";
import "../contracts/MevBotOmni.sol";

contract MevBotOmniAllowlistFreezeTest is Test {
    address owner = address(0xA11CE);
    address operator = address(0xB0B);

    // minimal placeholder addresses for constructor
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

    function test_revokeRouter_worksBeforeFreeze() public {
        address r = address(0x123456);

        vm.prank(owner);
        omni.setRouterAllowed(r, true);
        assertTrue(omni.routerAllowed(r));

        vm.prank(owner);
        omni.revokeRouter(r);
        assertFalse(omni.routerAllowed(r));
    }

    function test_freezeRouterAllowlist_blocksSetAndRevoke() public {
        address r = address(0x123456);

        vm.prank(owner);
        omni.freezeRouterAllowlist();
        assertTrue(omni.routerAllowlistFrozen());

        vm.prank(owner);
        vm.expectRevert(MevBotOmni.AllowlistFrozen.selector);
        omni.setRouterAllowed(r, true);

        vm.prank(owner);
        vm.expectRevert(MevBotOmni.AllowlistFrozen.selector);
        omni.revokeRouter(r);
    }
}