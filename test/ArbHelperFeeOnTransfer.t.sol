// SPDX-License-Identifier: MIT
pragma solidity ^0.8.24;

import "../contracts/ArbHelper.sol";

contract MockTaxToken {
    mapping(address => uint256) public balanceOf;
    uint256 public immutable taxBps;

    constructor(uint256 taxBps_) {
        taxBps = taxBps_;
    }

    function mint(address to, uint256 amount) external {
        balanceOf[to] += amount;
    }

    function transfer(address to, uint256 amount) external returns (bool) {
        balanceOf[msg.sender] -= amount;
        uint256 tax = (amount * taxBps) / 10_000;
        balanceOf[to] += amount - tax;
        balanceOf[address(0)] += tax;
        return true;
    }
}

contract MockV2Pair {
    address public immutable token0;
    address public immutable token1;
    uint112 private reserve0;
    uint112 private reserve1;

    constructor(address token0_, address token1_, uint112 reserve0_, uint112 reserve1_) {
        token0 = token0_;
        token1 = token1_;
        reserve0 = reserve0_;
        reserve1 = reserve1_;
        MockTaxToken(token0_).mint(address(this), reserve0_);
        MockTaxToken(token1_).mint(address(this), reserve1_);
    }

    function getReserves() external view returns (uint112, uint112, uint32) {
        return (reserve0, reserve1, 0);
    }

    function swap(uint256 amount0Out, uint256 amount1Out, address to, bytes calldata) external {
        require(amount0Out < reserve0 && amount1Out < reserve1, "LIQ");
        if (amount0Out > 0) require(MockTaxToken(token0).transfer(to, amount0Out), "T0");
        if (amount1Out > 0) require(MockTaxToken(token1).transfer(to, amount1Out), "T1");

        uint256 balance0 = MockTaxToken(token0).balanceOf(address(this));
        uint256 balance1 = MockTaxToken(token1).balanceOf(address(this));
        uint256 amount0In = balance0 > uint256(reserve0) - amount0Out
            ? balance0 - (uint256(reserve0) - amount0Out)
            : 0;
        uint256 amount1In = balance1 > uint256(reserve1) - amount1Out
            ? balance1 - (uint256(reserve1) - amount1Out)
            : 0;
        require(amount0In > 0 || amount1In > 0, "INPUT");

        uint256 adjusted0 = balance0 * 1000 - amount0In * 3;
        uint256 adjusted1 = balance1 * 1000 - amount1In * 3;
        require(adjusted0 * adjusted1 >= uint256(reserve0) * uint256(reserve1) * 1_000_000, "K");
        reserve0 = uint112(balance0);
        reserve1 = uint112(balance1);
    }
}

contract ArbHelperFeeOnTransferTest {
    function test_v2SwapUsesActualPairReceivedAmount() external {
        MockTaxToken outputToken = new MockTaxToken(0);
        MockTaxToken taxedInput = new MockTaxToken(1_000); // 10% transfer tax
        uint112 reserve = uint112(1_000_000 ether);
        MockV2Pair pair = new MockV2Pair(
            address(outputToken),
            address(taxedInput),
            reserve,
            reserve
        );
        ArbHelper helper = new ArbHelper();
        taxedInput.mint(address(helper), 1_000 ether);

        helper.v2SwapAllBalance(address(taxedInput), address(pair), address(this));

        require(outputToken.balanceOf(address(this)) > 0, "NO_OUTPUT");
        require(taxedInput.balanceOf(address(helper)) == 0, "INPUT_REMAINS");
        (uint112 nextReserve0, uint112 nextReserve1,) = pair.getReserves();
        require(nextReserve0 < reserve, "NO_OUTPUT_LEFT_PAIR");
        require(nextReserve1 > reserve, "PAIR_DID_NOT_RECEIVE_INPUT");
    }
}
