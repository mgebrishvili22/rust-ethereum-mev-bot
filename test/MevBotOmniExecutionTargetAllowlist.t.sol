// SPDX-License-Identifier: MIT
pragma solidity ^0.8.20;

import "forge-std/Test.sol";
import "../contracts/MevBotOmni.sol";

contract OmniExecutionAllowlistTestWETH {
    mapping(address => uint256) public balanceOf;

    function approve(address, uint256) external pure returns (bool) {
        return true;
    }
}

contract OmniExecutionAllowlistHarness is MevBotOmni {
    constructor(address weth)
        MevBotOmni(
            address(this),
            address(this),
            weth,
            address(0x1001),
            address(0x1002),
            address(0x1003),
            bytes32(uint256(1)),
            address(0),
            bytes32(0)
        )
    {}

    function setTargetAllowed(address target, bool allowed) external {
        this.setExecutionTargetAllowed(target, allowed);
    }

    function execute(bytes calldata packedCalls) external {
        this.executeUltra(packedCalls, 0, 0);
    }
}

contract MevBotOmniExecutionTargetAllowlistTest is Test {
    address internal constant TARGET = address(0xBEEF);
    OmniExecutionAllowlistHarness internal bot;

    function setUp() public {
        bot = new OmniExecutionAllowlistHarness(address(new OmniExecutionAllowlistTestWETH()));
    }

    function testPackedTargetIsDeniedUntilOwnerExplicitlyAllowsIt() public {
        bytes memory packedCalls = abi.encodePacked(uint8(1), TARGET, uint256(0), uint16(0));

        assertFalse(bot.executionTargetAllowed(TARGET));
        vm.expectRevert(MevBotOmni.TargetNotAllowed.selector);
        bot.execute(packedCalls);

        bot.setTargetAllowed(TARGET, true);
        assertTrue(bot.executionTargetAllowed(TARGET));
        bot.execute(packedCalls);
    }
}
