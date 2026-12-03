// SPDX-License-Identifier: MIT
pragma solidity ^0.8.20;

import "forge-std/Test.sol";
import "../contracts/MevBotOmniV2.sol";

contract ProfitFloorMockWETH {
    mapping(address => uint256) public balanceOf;

    function approve(address, uint256) external pure returns (bool) {
        return true;
    }

    function mint(address to, uint256 amount) external {
        balanceOf[to] += amount;
    }

    function withdraw(uint256 amount) external {
        balanceOf[msg.sender] -= amount;
        (bool ok,) = payable(msg.sender).call{value: amount}("");
        require(ok, "mock WETH withdraw failed");
    }

    receive() external payable {}
}

contract ProfitFloorHarness is MevBotOmniV2 {
    constructor(address weth)
        MevBotOmniV2(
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

    function finalizeProfit(uint256 preBalance, uint256 minRetainedProfit, uint8 bribePct) external {
        _finalizeProfit(WETH, preBalance, minRetainedProfit, bribePct);
    }
}

contract MevBotOmniV2ProfitFloorTest is Test {
    ProfitFloorMockWETH internal weth;
    ProfitFloorHarness internal bot;
    address internal constant COINBASE = address(0xBEEF);

    function setUp() public {
        vm.coinbase(COINBASE);
        weth = new ProfitFloorMockWETH();
        bot = new ProfitFloorHarness(address(weth));
        vm.deal(address(weth), 1_000);
    }

    function testZeroBribeRetainsMinimumProfit() public {
        weth.mint(address(bot), 100);

        bot.finalizeProfit(0, 100, 0);

        assertEq(weth.balanceOf(address(bot)), 100);
        assertEq(COINBASE.balance, 0);
    }

    function testPartialBribeChecksMinimumAfterPayment() public {
        weth.mint(address(bot), 100);

        bot.finalizeProfit(0, 75, 25);

        assertEq(weth.balanceOf(address(bot)), 75);
        assertEq(COINBASE.balance, 25);
    }

    function testPartialBribeRevertsWhenRetainedProfitIsBelowFloor() public {
        weth.mint(address(bot), 100);
        vm.expectRevert(MevBotOmniV2.ProfitFail.selector);

        bot.finalizeProfit(0, 76, 25);
    }

    function testFullBribeCannotPassPositiveRetainedFloor() public {
        weth.mint(address(bot), 100);
        vm.expectRevert(MevBotOmniV2.ProfitFail.selector);

        bot.finalizeProfit(0, 1, 100);
    }
}
