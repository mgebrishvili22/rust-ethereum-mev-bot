// SPDX-License-Identifier: MIT
pragma solidity ^0.8.20;

import "forge-std/Test.sol";
import "../contracts/MevBotOmniV2.sol";

library AccountingPackedTestCodec {
    function oneCall(address[] memory accountingTokens, address target, bytes memory payload)
        internal
        pure
        returns (bytes memory packedCalls)
    {
        packedCalls = abi.encodePacked(uint8(0xA2), uint8(accountingTokens.length));
        for (uint256 i = 0; i < accountingTokens.length; i++) {
            packedCalls = abi.encodePacked(packedCalls, accountingTokens[i]);
        }
        packedCalls = abi.encodePacked(
            packedCalls, uint8(1), target, uint256(0), uint16(payload.length), payload
        );
    }
}

contract FlashAccountingGuardHarness is MevBotOmniV2 {
    constructor()
        MevBotOmniV2(
            address(this),
            address(this),
            address(0x1),
            address(0x1001),
            address(0x1002),
            address(0x1003),
            bytes32(uint256(1)),
            address(0),
            bytes32(0)
        )
    {}

    function callBalancer(address[] memory tokens, uint256[] memory amounts) external {
        this.requestBalancerFlashLoan(tokens, amounts, "");
    }

    function callUniswapV3(uint256 amount0, uint256 amount1) external {
        this.requestUniV3Flash(
            address(0x2001), address(0x3001), address(0x3002), 500, amount0, amount1, 0, 0, ""
        );
    }

    function callUniswapV2(uint256 amount0, uint256 amount1) external {
        this.requestUniV2Flash(address(0x4001), amount0, amount1, false, 0, 0, "");
    }
}

interface IFlashLoanTestReceiver {
    function receiveFlashLoan(
        address[] memory tokens,
        uint256[] memory amounts,
        uint256[] memory feeAmounts,
        bytes memory userData
    ) external;
}

contract FlashAccountingTestToken is IERC20 {
    mapping(address => uint256) public override balanceOf;
    mapping(address => mapping(address => uint256)) public allowance;
    address public tradeTarget;

    function setTradeTarget(address target) external {
        tradeTarget = target;
    }

    function mint(address to, uint256 amount) external {
        balanceOf[to] += amount;
    }

    function swapBalance(address account, uint256 amountIn, uint256 amountOut) external {
        require(msg.sender == tradeTarget, "not trade target");
        balanceOf[account] -= amountIn;
        balanceOf[account] += amountOut;
    }

    function transfer(address to, uint256 amount) external override returns (bool) {
        balanceOf[msg.sender] -= amount;
        balanceOf[to] += amount;
        return true;
    }

    function approve(address spender, uint256 amount) external override returns (bool) {
        allowance[msg.sender][spender] = amount;
        return true;
    }

    function transferFrom(address from, address to, uint256 amount) external override returns (bool) {
        uint256 approved = allowance[from][msg.sender];
        require(approved >= amount, "allowance too small");
        if (approved != type(uint256).max) allowance[from][msg.sender] = approved - amount;
        balanceOf[from] -= amount;
        balanceOf[to] += amount;
        return true;
    }
}

contract FlashAccountingTestTrade {
    function swap(address token, uint256 amountIn, uint256 amountOut) external {
        FlashAccountingTestToken(token).swapBalance(msg.sender, amountIn, amountOut);
    }

    function spendOtherTokenAndMintBorrowed(
        address borrowedToken,
        address otherToken,
        uint256 otherAmountIn,
        uint256 borrowedAmountOut
    ) external {
        FlashAccountingTestToken(otherToken).swapBalance(msg.sender, otherAmountIn, 0);
        FlashAccountingTestToken(borrowedToken).swapBalance(msg.sender, 0, borrowedAmountOut);
    }
}

contract FlashAccountingTestVault is IBalancerVault {
    uint256 public fee = 5;
    bool public returnMalformedFeeArray;

    function setMalformedFeeArray(bool malformed) external {
        returnMalformedFeeArray = malformed;
    }

    function flashLoan(
        address recipient,
        address[] memory tokens,
        uint256[] memory amounts,
        bytes memory userData
    ) external override {
        require(tokens.length == 1 && amounts.length == 1, "test vault expects one asset");
        require(IERC20(tokens[0]).transfer(recipient, amounts[0]), "loan transfer failed");

        uint256[] memory feeAmounts = new uint256[](returnMalformedFeeArray ? 0 : 1);
        if (!returnMalformedFeeArray) feeAmounts[0] = fee;
        IFlashLoanTestReceiver(recipient).receiveFlashLoan(tokens, amounts, feeAmounts, userData);
    }
}

interface IFlashAccountingAaveReceiver {
    function executeOperation(
        address[] calldata assets,
        uint256[] calldata amounts,
        uint256[] calldata premiums,
        address initiator,
        bytes calldata params
    ) external returns (bool);
}

contract FlashAccountingTestAavePool is IAavePool {
    uint256 public premium = 5;

    function flashLoan(
        address receiverAddress,
        address[] calldata assets,
        uint256[] calldata amounts,
        uint256[] calldata interestRateModes,
        address onBehalfOf,
        bytes calldata params,
        uint16
    ) external override {
        require(assets.length == 1 && amounts.length == 1 && interestRateModes.length == 1, "test pool expects one asset");
        require(IERC20(assets[0]).transfer(receiverAddress, amounts[0]), "loan transfer failed");
        uint256[] memory premiums = new uint256[](1);
        premiums[0] = premium;
        require(
            IFlashAccountingAaveReceiver(receiverAddress).executeOperation(
                assets, amounts, premiums, onBehalfOf, params
            ),
            "callback rejected"
        );
        require(
            IERC20(assets[0]).transferFrom(receiverAddress, address(this), amounts[0] + premium),
            "repayment pull failed"
        );
    }
}

interface IFlashAccountingMakerReceiver {
    function onFlashLoan(address initiator, address token, uint256 amount, uint256 fee, bytes calldata data)
        external
        returns (bytes32);
}

contract FlashAccountingTestMakerFlash {
    uint256 public fee = 5;

    function flashLoan(address receiver, address token, uint256 amount, bytes calldata data) external returns (bool) {
        require(IERC20(token).transfer(receiver, amount), "Maker loan transfer failed");
        bytes32 callbackResult = IFlashAccountingMakerReceiver(receiver).onFlashLoan(
            receiver, token, amount, fee, data
        );
        require(callbackResult == keccak256("ERC3156FlashBorrower.onFlashLoan"), "Maker callback failed");
        require(IERC20(token).transferFrom(receiver, address(this), amount + fee), "Maker repayment pull failed");
        return true;
    }
}

interface IFlashAccountingMorphoReceiver {
    function onMorphoFlashLoan(uint256 assets, bytes calldata data) external;
}

contract FlashAccountingTestMorpho {
    function flashLoan(address token, uint256 assets, bytes calldata data) external {
        require(IERC20(token).transfer(msg.sender, assets), "Morpho loan transfer failed");
        IFlashAccountingMorphoReceiver(msg.sender).onMorphoFlashLoan(assets, data);
        require(IERC20(token).transferFrom(msg.sender, address(this), assets), "Morpho repayment pull failed");
    }
}

interface IFlashAccountingV4Receiver {
    function unlockCallback(bytes calldata data) external returns (bytes memory);
}

contract FlashAccountingTestPoolManager {
    function unlock(bytes calldata data) external returns (bytes memory) {
        return IFlashAccountingV4Receiver(msg.sender).unlockCallback(data);
    }
}

interface IFlashAccountingV3Receiver {
    function uniswapV3FlashCallback(uint256 fee0, uint256 fee1, bytes calldata data) external;
}

contract FlashAccountingTestV3Pool {
    function flash(address receiver, uint256 amount0, uint256 amount1, bytes calldata data) external {
        (address token0, address token1,,,,,,) = abi.decode(
            data,
            (address, address, uint24, uint256, uint256, uint256, uint8, bytes)
        );
        if (amount0 > 0) require(IERC20(token0).transfer(receiver, amount0), "V3 token0 loan failed");
        if (amount1 > 0) require(IERC20(token1).transfer(receiver, amount1), "V3 token1 loan failed");
        IFlashAccountingV3Receiver(receiver).uniswapV3FlashCallback(
            amount0 > 0 ? 5 : 0,
            amount1 > 0 ? 5 : 0,
            data
        );
    }
}

interface IFlashAccountingV2Receiver {
    function uniswapV2Call(address sender, uint256 amount0, uint256 amount1, bytes calldata data) external;
}

contract FlashAccountingTestV2Pair {
    address public immutable token0;
    address public immutable token1;

    constructor(address token0_, address token1_) {
        token0 = token0_;
        token1 = token1_;
    }

    function swap(uint256 amount0Out, uint256 amount1Out, address to, bytes calldata data) external {
        if (amount0Out > 0) require(IERC20(token0).transfer(to, amount0Out), "V2 token0 loan failed");
        if (amount1Out > 0) require(IERC20(token1).transfer(to, amount1Out), "V2 token1 loan failed");
        IFlashAccountingV2Receiver(to).uniswapV2Call(msg.sender, amount0Out, amount1Out, data);
    }
}

contract SingleAssetFlashAccountingHarness is MevBotOmniV2 {
    constructor(address vault)
        MevBotOmniV2(
            address(this),
            address(this),
            address(0x1),
            vault,
            address(0x1002),
            address(0x1003),
            bytes32(uint256(1)),
            address(0),
            bytes32(0)
        )
    {}

    function allowTarget(address target) external {
        this.setExecutionTargetAllowed(target, true);
    }

    function revokeTarget(address target) external {
        this.setExecutionTargetAllowed(target, false);
    }

    function executeBalancer(
        address token,
        uint256 amount,
        uint256 minProfit,
        bytes calldata packedCalls
    ) external {
        address[] memory tokens = new address[](1);
        tokens[0] = token;
        uint256[] memory amounts = new uint256[](1);
        amounts[0] = amount;
        this.requestBalancerFlashLoan(tokens, amounts, abi.encodePacked(minProfit, uint8(0), packedCalls));
    }
}

contract SingleAssetAaveAccountingHarness is MevBotOmniV2 {
    constructor(address aavePool)
        MevBotOmniV2(
            address(this),
            address(this),
            address(0x1),
            address(0x1001),
            aavePool,
            address(0x1003),
            bytes32(uint256(1)),
            address(0),
            bytes32(0)
        )
    {}

    function allowTarget(address target) external {
        this.setExecutionTargetAllowed(target, true);
    }

    function revokeTarget(address target) external {
        this.setExecutionTargetAllowed(target, false);
    }

    function executeAave(
        address token,
        uint256 amount,
        uint256 minProfit,
        address target,
        bytes calldata payload
    ) external {
        address[] memory assets = new address[](1);
        assets[0] = token;
        uint256[] memory amounts = new uint256[](1);
        amounts[0] = amount;
        address[] memory targets = new address[](1);
        targets[0] = target;
        bytes[] memory payloads = new bytes[](1);
        payloads[0] = payload;
        uint256[] memory values = new uint256[](1);
        address[] memory accountingTokens = new address[](1);
        accountingTokens[0] = token;
        this.requestAaveFlashLoan(
            assets,
            amounts,
            abi.encode(targets, payloads, values, minProfit, uint8(0), accountingTokens)
        );
    }

    function executeAaveWithAccountingTokens(
        address token,
        uint256 amount,
        uint256 minProfit,
        address target,
        bytes calldata payload,
        address[] calldata accountingTokens
    ) external {
        address[] memory assets = new address[](1);
        assets[0] = token;
        uint256[] memory amounts = new uint256[](1);
        amounts[0] = amount;
        address[] memory targets = new address[](1);
        targets[0] = target;
        bytes[] memory payloads = new bytes[](1);
        payloads[0] = payload;
        uint256[] memory values = new uint256[](1);
        this.requestAaveFlashLoan(
            assets,
            amounts,
            abi.encode(targets, payloads, values, minProfit, uint8(0), accountingTokens)
        );
    }

    function executeSpark(
        address token,
        uint256 amount,
        uint256 minProfit,
        address target,
        bytes calldata payload
    ) external {
        address[] memory assets = new address[](1);
        assets[0] = token;
        uint256[] memory amounts = new uint256[](1);
        amounts[0] = amount;
        address[] memory targets = new address[](1);
        targets[0] = target;
        bytes[] memory payloads = new bytes[](1);
        payloads[0] = payload;
        uint256[] memory values = new uint256[](1);
        address[] memory accountingTokens = new address[](1);
        accountingTokens[0] = token;
        this.requestSparkFlashLoan(
            assets,
            amounts,
            abi.encode(targets, payloads, values, minProfit, uint8(0), accountingTokens)
        );
    }
}

contract SingleAssetMakerAccountingHarness is MevBotOmniV2 {
    constructor()
        MevBotOmniV2(
            address(this),
            address(this),
            address(0x1),
            address(0x1001),
            address(0x1002),
            address(0x1003),
            bytes32(uint256(1)),
            address(0),
            bytes32(0)
        )
    {}

    function allowTarget(address target) external {
        this.setExecutionTargetAllowed(target, true);
    }

    function executeMaker(uint256 amount, uint256 minProfit, address target, bytes calldata payload) external {
        address[] memory accountingTokens = new address[](1);
        accountingTokens[0] = DAI;
        bytes memory packedCalls = AccountingPackedTestCodec.oneCall(accountingTokens, target, payload);
        this.requestMakerFlash(amount, minProfit, 0, packedCalls);
    }
}

contract SingleAssetMorphoAccountingHarness is MevBotOmniV2 {
    constructor()
        MevBotOmniV2(
            address(this),
            address(this),
            address(0x1),
            address(0x1001),
            address(0x1002),
            address(0x1003),
            bytes32(uint256(1)),
            address(0),
            bytes32(0)
        )
    {}

    function allowTarget(address target) external {
        this.setExecutionTargetAllowed(target, true);
    }

    function executeMorpho(
        address token,
        uint256 amount,
        uint256 minProfit,
        address target,
        bytes calldata payload
    ) external {
        address[] memory accountingTokens = new address[](1);
        accountingTokens[0] = token;
        bytes memory packedCalls = AccountingPackedTestCodec.oneCall(accountingTokens, target, payload);
        this.requestMorphoFlash(token, amount, minProfit, 0, packedCalls);
    }
}

contract SingleAssetV4AccountingHarness is MevBotOmniV2 {
    constructor()
        MevBotOmniV2(
            address(this),
            address(this),
            address(0x5004),
            address(0x1001),
            address(0x1002),
            address(0x1003),
            bytes32(uint256(1)),
            address(0),
            bytes32(0)
        )
    {}

    function allowTarget(address target) external {
        this.setExecutionTargetAllowed(target, true);
    }

    function executeV4Accounting(bytes calldata packedCalls, uint256 minProfit) external {
        this.executeV4FreeFlash(packedCalls, minProfit, 0);
    }
}

interface ICallbackAuthorizationReceiver {
    function uniswapV3SwapCallback(int256 amount0Delta, int256 amount1Delta, bytes calldata data) external;
    function uniswapV3FlashCallback(uint256 fee0, uint256 fee1, bytes calldata data) external;
}

contract CallbackAuthorizationTarget {
    error TargetCalled();

    function revertWhenCalled() external pure {
        revert TargetCalled();
    }

    function mintProfit(address token, uint256 amount) external {
        FlashAccountingTestToken(token).mint(msg.sender, amount);
    }
}

/// @dev Etched at a CREATE2-derived V3 pool address to exercise the real callback caller check.
contract CallbackAuthorizationV3Pool {
    bool public alterFlashData;

    function triggerSwap(address receiver, address token0, address token1, uint24 fee) external {
        ICallbackAuthorizationReceiver(receiver).uniswapV3SwapCallback(1, 0, abi.encode(token0, token1, fee));
    }

    function triggerFlash(address receiver, bytes calldata data) external {
        ICallbackAuthorizationReceiver(receiver).uniswapV3FlashCallback(0, 0, data);
    }

    function flash(address receiver, uint256 amount0, uint256 amount1, bytes calldata data) external {
        (
            address token0,
            address token1,
            uint24 fee,
            uint256 encodedAmount0,
            uint256 encodedAmount1,
            uint256 minProfit,
            uint8 bribePct,
            bytes memory packedCalls
        ) = abi.decode(data, (address, address, uint24, uint256, uint256, uint256, uint8, bytes));
        require(encodedAmount0 == amount0 && encodedAmount1 == amount1, "request amount mismatch");
        require(IERC20(token0).transfer(receiver, amount0), "token0 loan failed");
        if (amount1 > 0) require(IERC20(token1).transfer(receiver, amount1), "token1 loan failed");

        bytes memory callbackData = data;
        if (alterFlashData) {
            callbackData = abi.encode(token0, token1, fee, amount0 + 1, amount1, minProfit, bribePct, packedCalls);
        }
        ICallbackAuthorizationReceiver(receiver).uniswapV3FlashCallback(0, 0, callbackData);
    }
}

contract CallbackAuthorizationHarness is MevBotOmniV2 {
    constructor(address factory, bytes32 initCodeHash, address pancakeFactory, bytes32 pancakeInitCodeHash)
        MevBotOmniV2(
            address(this),
            address(this),
            address(0x1),
            address(0x1001),
            address(0x1002),
            factory,
            initCodeHash,
            pancakeFactory,
            pancakeInitCodeHash
        )
    {}

    function allowTarget(address target) external {
        this.setExecutionTargetAllowed(target, true);
    }

    function executeV3Flash(
        address pool,
        address token0,
        address token1,
        uint24 fee,
        uint256 amount0,
        uint256 amount1,
        uint256 minProfit,
        bytes calldata packedCalls
    ) external {
        this.requestUniV3Flash(pool, token0, token1, fee, amount0, amount1, minProfit, 0, packedCalls);
    }

    function executeV2Flash(address pair, uint256 amount0Out, uint256 minProfit, bytes calldata packedCalls) external {
        this.requestUniV2Flash(pair, amount0Out, 0, false, minProfit, 0, packedCalls);
    }
}

contract MevBotOmniV2FlashAccountingGuardsTest is Test {
    FlashAccountingGuardHarness internal bot;
    FlashAccountingTestToken internal token;
    FlashAccountingTestTrade internal trade;
    FlashAccountingTestVault internal vault;
    SingleAssetFlashAccountingHarness internal accountingBot;
    FlashAccountingTestAavePool internal aavePool;
    SingleAssetAaveAccountingHarness internal aaveAccountingBot;
    SingleAssetMakerAccountingHarness internal makerAccountingBot;
    SingleAssetMorphoAccountingHarness internal morphoAccountingBot;
    SingleAssetV4AccountingHarness internal v4AccountingBot;
    FlashAccountingTestToken internal daiToken;
    FlashAccountingTestToken internal wethToken;

    function setUp() public {
        bot = new FlashAccountingGuardHarness();
        token = new FlashAccountingTestToken();
        trade = new FlashAccountingTestTrade();
        vault = new FlashAccountingTestVault();
        accountingBot = new SingleAssetFlashAccountingHarness(address(vault));
        aavePool = new FlashAccountingTestAavePool();
        aaveAccountingBot = new SingleAssetAaveAccountingHarness(address(aavePool));
        makerAccountingBot = new SingleAssetMakerAccountingHarness();
        morphoAccountingBot = new SingleAssetMorphoAccountingHarness();
        v4AccountingBot = new SingleAssetV4AccountingHarness();
        address daiAddress = makerAccountingBot.DAI();
        FlashAccountingTestToken daiImplementation = new FlashAccountingTestToken();
        vm.etch(daiAddress, address(daiImplementation).code);
        daiToken = FlashAccountingTestToken(daiAddress);
        daiToken.setTradeTarget(address(trade));

        address makerPool = makerAccountingBot.DSS_FLASH();
        FlashAccountingTestMakerFlash makerImplementation = new FlashAccountingTestMakerFlash();
        vm.etch(makerPool, address(makerImplementation).code);
        vm.store(makerPool, bytes32(0), bytes32(uint256(5)));

        address morphoPool = morphoAccountingBot.MORPHO_BLUE();
        FlashAccountingTestMorpho morphoImplementation = new FlashAccountingTestMorpho();
        vm.etch(morphoPool, address(morphoImplementation).code);
        address v4PoolManager = v4AccountingBot.UNISWAP_V4_POOL_MANAGER();
        FlashAccountingTestPoolManager v4PoolManagerImplementation = new FlashAccountingTestPoolManager();
        vm.etch(v4PoolManager, address(v4PoolManagerImplementation).code);
        address wethAddress = v4AccountingBot.WETH();
        FlashAccountingTestToken wethImplementation = new FlashAccountingTestToken();
        vm.etch(wethAddress, address(wethImplementation).code);
        wethToken = FlashAccountingTestToken(wethAddress);
        wethToken.setTradeTarget(address(trade));
        token.setTradeTarget(address(trade));
        accountingBot.allowTarget(address(trade));
        aaveAccountingBot.allowTarget(address(trade));
        makerAccountingBot.allowTarget(address(trade));
        morphoAccountingBot.allowTarget(address(trade));
        v4AccountingBot.allowTarget(address(trade));
    }

    function testUniswapV3CallbackRepaysFeeAndPassesRouteAccounting() public {
        address token0Address = address(0x6001);
        address token1Address = address(0x6002);
        address factory = address(0xF001);
        bytes32 initCodeHash = bytes32(uint256(0x1234));
        uint24 feeTier = 500;
        bytes32 salt = keccak256(abi.encode(token0Address, token1Address, feeTier));
        address poolAddress = address(uint160(uint256(keccak256(
            abi.encodePacked(hex"ff", factory, salt, initCodeHash)
        ))));
        CallbackAuthorizationHarness v3Bot = new CallbackAuthorizationHarness(
            factory, initCodeHash, address(0), bytes32(0)
        );
        FlashAccountingTestToken token0Implementation = new FlashAccountingTestToken();
        vm.etch(token0Address, address(token0Implementation).code);
        FlashAccountingTestToken token0 = FlashAccountingTestToken(token0Address);
        token0.setTradeTarget(address(trade));
        token0.mint(poolAddress, 1_000);
        token0.mint(address(v3Bot), 7);
        FlashAccountingTestV3Pool poolImplementation = new FlashAccountingTestV3Pool();
        vm.etch(poolAddress, address(poolImplementation).code);
        v3Bot.allowTarget(address(trade));

        address[] memory accountingTokens = new address[](1);
        accountingTokens[0] = token0Address;
        bytes memory payload = abi.encodeWithSelector(
            FlashAccountingTestTrade.swap.selector, token0Address, 100, 115
        );
        bytes memory packedCalls = AccountingPackedTestCodec.oneCall(accountingTokens, address(trade), payload);

        v3Bot.executeV3Flash(poolAddress, token0Address, token1Address, feeTier, 100, 0, 10, packedCalls);

        assertEq(token0.balanceOf(poolAddress), 1_005, "V3 pool did not receive principal plus fee");
        assertEq(token0.balanceOf(address(v3Bot)), 17, "V3 retained profit accounting mismatch");
    }

    function testUniswapV2CallbackRepaysFeeAndPassesRouteAccounting() public {
        address token0Address = address(0x6001);
        address token1Address = address(0x6002);
        CallbackAuthorizationHarness v2Bot = new CallbackAuthorizationHarness(
            address(0xF001), bytes32(uint256(0x1234)), address(0), bytes32(0)
        );
        address factory = v2Bot.UNIV2_FACTORY();
        bytes32 initCodeHash = v2Bot.UNIV2_INIT_HASH();
        bytes32 salt = keccak256(abi.encodePacked(token0Address, token1Address));
        address pairAddress = address(uint160(uint256(keccak256(
            abi.encodePacked(hex"ff", factory, salt, initCodeHash)
        ))));
        FlashAccountingTestToken token0Implementation = new FlashAccountingTestToken();
        vm.etch(token0Address, address(token0Implementation).code);
        FlashAccountingTestToken token0 = FlashAccountingTestToken(token0Address);
        token0.setTradeTarget(address(trade));
        token0.mint(pairAddress, 1_000);
        token0.mint(address(v2Bot), 7);
        FlashAccountingTestV2Pair pairImplementation = new FlashAccountingTestV2Pair(
            token0Address, token1Address
        );
        vm.etch(pairAddress, address(pairImplementation).code);
        v2Bot.allowTarget(address(trade));

        address[] memory accountingTokens = new address[](1);
        accountingTokens[0] = token0Address;
        bytes memory payload = abi.encodeWithSelector(
            FlashAccountingTestTrade.swap.selector, token0Address, 100, 115
        );
        bytes memory packedCalls = AccountingPackedTestCodec.oneCall(accountingTokens, address(trade), payload);

        v2Bot.executeV2Flash(pairAddress, 100, 10, packedCalls);

        assertEq(token0.balanceOf(pairAddress), 1_001, "V2 pair did not receive principal plus fee");
        assertEq(token0.balanceOf(address(v2Bot)), 21, "V2 retained profit accounting mismatch");
    }

    function testRejectsMultiAssetBalancerLoanBeforeCallback() public {
        address[] memory tokens = new address[](2);
        tokens[0] = address(0x5001);
        tokens[1] = address(0x5002);
        uint256[] memory amounts = new uint256[](2);
        amounts[0] = 1;
        amounts[1] = 1;

        vm.expectRevert(MevBotOmniV2.PackedCallsInvalid.selector);
        bot.callBalancer(tokens, amounts);
    }

    function testRejectsBalancerArrayLengthMismatch() public {
        address[] memory tokens = new address[](1);
        tokens[0] = address(0x5001);
        uint256[] memory amounts = new uint256[](2);
        amounts[0] = 1;
        amounts[1] = 1;

        vm.expectRevert(MevBotOmniV2.PackedCallsInvalid.selector);
        bot.callBalancer(tokens, amounts);
    }

    function testRejectsBothSidedUniswapV3FlashLoan() public {
        vm.expectRevert(MevBotOmniV2.PackedCallsInvalid.selector);
        bot.callUniswapV3(1, 1);
    }

    function testRejectsZeroSidedUniswapV3FlashLoan() public {
        vm.expectRevert(MevBotOmniV2.PackedCallsInvalid.selector);
        bot.callUniswapV3(0, 0);
    }

    function testRejectsBothSidedUniswapV2FlashSwap() public {
        vm.expectRevert(MevBotOmniV2.PackedCallsInvalid.selector);
        bot.callUniswapV2(1, 1);
    }

    function testRejectsZeroSidedUniswapV2FlashSwap() public {
        vm.expectRevert(MevBotOmniV2.PackedCallsInvalid.selector);
        bot.callUniswapV2(0, 0);
    }

    function testSingleAssetCallbackRepaysPrincipalAndFeeBeforeProfitFloor() public {
        token.mint(address(vault), 1_000);
        token.mint(address(accountingBot), 7);
        bytes memory payload = abi.encodeWithSelector(
            FlashAccountingTestTrade.swap.selector, address(token), 100, 115
        );
        address[] memory accountingTokens = new address[](1);
        accountingTokens[0] = address(token);
        bytes memory packedCalls = AccountingPackedTestCodec.oneCall(accountingTokens, address(trade), payload);

        vm.expectEmit(true, false, false, true, address(accountingBot));
        emit MevBotOmniV2.ArbitrageExecuted(address(token), 10, 0);
        accountingBot.executeBalancer(address(token), 100, 10, packedCalls);

        assertEq(token.balanceOf(address(vault)), 1_005, "vault did not receive principal plus fee");
        assertEq(token.balanceOf(address(accountingBot)), 17, "retained profit/baseline accounting mismatch");
    }

    function testPackedCallRevertsWhenExecutionTargetIsNotAllowlisted() public {
        token.mint(address(vault), 1_000);
        accountingBot.revokeTarget(address(trade));

        bytes memory payload = abi.encodeWithSelector(
            FlashAccountingTestTrade.swap.selector, address(token), 100, 115
        );
        address[] memory accountingTokens = new address[](1);
        accountingTokens[0] = address(token);
        bytes memory packedCalls = AccountingPackedTestCodec.oneCall(accountingTokens, address(trade), payload);

        vm.expectRevert(MevBotOmniV2.TargetNotAllowed.selector);
        accountingBot.executeBalancer(address(token), 100, 1, packedCalls);
    }

    function testCallbackRevertsWhenFeeArrayShapeIsInvalid() public {
        token.mint(address(vault), 1_000);
        vault.setMalformedFeeArray(true);
        bytes memory packedCalls = abi.encodePacked(uint8(0));

        vm.expectRevert(MevBotOmniV2.PackedCallsInvalid.selector);
        accountingBot.executeBalancer(address(token), 100, 0, packedCalls);
    }

    function testRetainedProfitFloorIncludesFlashFee() public {
        token.mint(address(vault), 1_000);
        token.mint(address(accountingBot), 7);
        bytes memory payload = abi.encodeWithSelector(
            FlashAccountingTestTrade.swap.selector, address(token), 100, 115
        );
        address[] memory accountingTokens = new address[](1);
        accountingTokens[0] = address(token);
        bytes memory packedCalls = AccountingPackedTestCodec.oneCall(accountingTokens, address(trade), payload);

        vm.expectRevert(MevBotOmniV2.ProfitFail.selector);
        accountingBot.executeBalancer(address(token), 100, 11, packedCalls);

        assertEq(token.balanceOf(address(vault)), 1_000, "failed execution changed vault funds");
        assertEq(token.balanceOf(address(accountingBot)), 7, "failed execution changed executor funds");
    }

    function testAaveCallbackPullsPremiumBeforeFinalBalanceAccounting() public {
        token.mint(address(aavePool), 1_000);
        token.mint(address(aaveAccountingBot), 7);
        bytes memory payload = abi.encodeWithSelector(
            FlashAccountingTestTrade.swap.selector, address(token), 100, 115
        );

        vm.expectEmit(true, false, false, true, address(aaveAccountingBot));
        emit MevBotOmniV2.ArbitrageExecuted(address(token), 10, 0);
        aaveAccountingBot.executeAave(address(token), 100, 10, address(trade), payload);

        assertEq(token.balanceOf(address(aavePool)), 1_005, "Aave pool did not receive principal plus premium");
        assertEq(token.balanceOf(address(aaveAccountingBot)), 17, "Aave retained balance accounting mismatch");
    }

    function testSparkCallbackPullsRuntimePremiumBeforeFinalBalanceAccounting() public {
        address sparkPool = aaveAccountingBot.SPARK_POOL();
        FlashAccountingTestAavePool implementation = new FlashAccountingTestAavePool();
        vm.etch(sparkPool, address(implementation).code);
        vm.store(sparkPool, bytes32(0), bytes32(uint256(5)));
        token.mint(sparkPool, 1_000);
        token.mint(address(aaveAccountingBot), 7);
        bytes memory payload = abi.encodeWithSelector(
            FlashAccountingTestTrade.swap.selector, address(token), 100, 115
        );

        aaveAccountingBot.executeSpark(address(token), 100, 10, address(trade), payload);

        assertEq(token.balanceOf(sparkPool), 1_005, "Spark did not receive principal plus runtime premium");
        assertEq(token.balanceOf(address(aaveAccountingBot)), 17, "Spark retained balance accounting mismatch");
    }

    function testMakerCallbackPullsPrincipalAndFeeBeforeFinalBalanceAccounting() public {
        address makerPool = makerAccountingBot.DSS_FLASH();
        daiToken.mint(makerPool, 1_000);
        daiToken.mint(address(makerAccountingBot), 7);
        bytes memory payload = abi.encodeWithSelector(
            FlashAccountingTestTrade.swap.selector, address(daiToken), 100, 115
        );

        makerAccountingBot.executeMaker(100, 10, address(trade), payload);

        assertEq(daiToken.balanceOf(makerPool), 1_005, "Maker did not receive principal plus fee");
        assertEq(daiToken.balanceOf(address(makerAccountingBot)), 17, "Maker retained balance accounting mismatch");
    }

    function testMorphoCallbackPullsPrincipalBeforeFinalBalanceAccounting() public {
        address morphoPool = morphoAccountingBot.MORPHO_BLUE();
        token.mint(morphoPool, 1_000);
        token.mint(address(morphoAccountingBot), 7);
        bytes memory payload = abi.encodeWithSelector(
            FlashAccountingTestTrade.swap.selector, address(token), 100, 115
        );

        morphoAccountingBot.executeMorpho(address(token), 100, 10, address(trade), payload);

        assertEq(token.balanceOf(morphoPool), 1_000, "Morpho principal repayment mismatch");
        assertEq(token.balanceOf(address(morphoAccountingBot)), 22, "Morpho retained balance accounting mismatch");
    }

    function testV4FreeFlashCannotSpendPreexistingRouteTokenToPassWethProfitFloor() public {
        FlashAccountingTestToken otherToken = new FlashAccountingTestToken();
        otherToken.setTradeTarget(address(trade));
        otherToken.mint(address(v4AccountingBot), 50);
        wethToken.mint(address(v4AccountingBot), 100);
        address[] memory accountingTokens = new address[](2);
        accountingTokens[0] = v4AccountingBot.WETH();
        accountingTokens[1] = address(otherToken);
        bytes memory payload = abi.encodeWithSelector(
            FlashAccountingTestTrade.spendOtherTokenAndMintBorrowed.selector,
            v4AccountingBot.WETH(),
            address(otherToken),
            5,
            20
        );
        bytes memory packedCalls = AccountingPackedTestCodec.oneCall(accountingTokens, address(trade), payload);

        vm.expectRevert(
            abi.encodeWithSelector(MevBotOmniV2.AccountingTokenLoss.selector, address(otherToken), 50, 45)
        );
        v4AccountingBot.executeV4Accounting(packedCalls, 10);

        assertEq(otherToken.balanceOf(address(v4AccountingBot)), 50, "reverted V4 route changed residual token");
        assertEq(wethToken.balanceOf(address(v4AccountingBot)), 100, "reverted V4 route changed WETH");
    }

    function testAaveRouteCannotSpendPreexistingNonBorrowTokenToPassProfitFloor() public {
        FlashAccountingTestToken otherToken = new FlashAccountingTestToken();
        otherToken.setTradeTarget(address(trade));
        token.mint(address(aavePool), 1_000);
        otherToken.mint(address(aaveAccountingBot), 50);

        bytes memory payload = abi.encodeWithSelector(
            FlashAccountingTestTrade.spendOtherTokenAndMintBorrowed.selector,
            address(token),
            address(otherToken),
            5,
            115
        );
        address[] memory accountingTokens = new address[](2);
        accountingTokens[0] = address(token);
        accountingTokens[1] = address(otherToken);

        vm.expectRevert(
            abi.encodeWithSelector(MevBotOmniV2.AccountingTokenLoss.selector, address(otherToken), 50, 45)
        );
        aaveAccountingBot.executeAaveWithAccountingTokens(
            address(token), 100, 10, address(trade), payload, accountingTokens
        );

        assertEq(otherToken.balanceOf(address(aaveAccountingBot)), 50, "reverted route spent the protected token");
        assertEq(token.balanceOf(address(aavePool)), 1_000, "reverted route changed lender funds");
    }

    function testAaveCallbackRejectsTargetOutsideExecutionAllowlist() public {
        token.mint(address(aavePool), 1_000);
        aaveAccountingBot.revokeTarget(address(trade));
        bytes memory payload = abi.encodeWithSelector(
            FlashAccountingTestTrade.swap.selector, address(token), 100, 115
        );

        vm.expectRevert(MevBotOmniV2.TargetNotAllowed.selector);
        aaveAccountingBot.executeAave(address(token), 100, 1, address(trade), payload);
    }

    function testSparkCallbackRejectsTargetOutsideExecutionAllowlist() public {
        address sparkPool = aaveAccountingBot.SPARK_POOL();
        FlashAccountingTestAavePool implementation = new FlashAccountingTestAavePool();
        vm.etch(sparkPool, address(implementation).code);
        vm.store(sparkPool, bytes32(0), bytes32(uint256(5)));
        token.mint(sparkPool, 1_000);
        aaveAccountingBot.revokeTarget(address(trade));
        bytes memory payload = abi.encodeWithSelector(
            FlashAccountingTestTrade.swap.selector, address(token), 100, 115
        );

        vm.expectRevert(MevBotOmniV2.TargetNotAllowed.selector);
        aaveAccountingBot.executeSpark(address(token), 100, 1, address(trade), payload);
    }
}

contract MevBotOmniV2CallbackAuthorizationTest is Test {
    address internal constant UNISWAP_FACTORY = address(0x1003);
    address internal constant PANCAKE_FACTORY = address(0x1004);
    bytes32 internal constant UNISWAP_INIT_HASH = bytes32(uint256(1));
    bytes32 internal constant PANCAKE_INIT_HASH = bytes32(uint256(2));
    uint24 internal constant FEE = 500;

    FlashAccountingTestToken internal token0;
    FlashAccountingTestToken internal token1;
    CallbackAuthorizationHarness internal bot;
    CallbackAuthorizationTarget internal target;

    function setUp() public {
        token0 = new FlashAccountingTestToken();
        token1 = new FlashAccountingTestToken();
        bot = new CallbackAuthorizationHarness(
            UNISWAP_FACTORY, UNISWAP_INIT_HASH, PANCAKE_FACTORY, PANCAKE_INIT_HASH
        );
        target = new CallbackAuthorizationTarget();
        bot.allowTarget(address(target));
    }

    function testUniswapSwapCallbackRejectsPoolTriggeredOutsideExecution() public {
        address pool = _installPool(UNISWAP_FACTORY, UNISWAP_INIT_HASH);
        token0.mint(address(bot), 100);

        vm.expectRevert(MevBotOmniV2.InvalidCallbackCaller.selector);
        CallbackAuthorizationV3Pool(pool).triggerSwap(address(bot), address(token0), address(token1), FEE);

        assertEq(token0.balanceOf(address(bot)), 100, "unauthorized callback transferred executor funds");
        assertEq(token0.balanceOf(pool), 0, "unauthorized pool received executor funds");
    }

    function testPancakeSwapCallbackRejectsPoolTriggeredOutsideExecution() public {
        address pool = _installPool(PANCAKE_FACTORY, PANCAKE_INIT_HASH);
        token0.mint(address(bot), 100);

        vm.expectRevert(MevBotOmniV2.InvalidCallbackCaller.selector);
        CallbackAuthorizationV3Pool(pool).triggerSwap(address(bot), address(token0), address(token1), FEE);

        assertEq(token0.balanceOf(address(bot)), 100, "unauthorized Pancake callback transferred executor funds");
        assertEq(token0.balanceOf(pool), 0, "unauthorized Pancake pool received executor funds");
    }

    function testUniswapFlashCallbackRejectsUnsolicitedPoolFlashBeforePackedCall() public {
        address pool = _installPool(UNISWAP_FACTORY, UNISWAP_INIT_HASH);
        bytes memory payload = abi.encodeWithSelector(CallbackAuthorizationTarget.revertWhenCalled.selector);
        address[] memory accountingTokens = new address[](1);
        accountingTokens[0] = address(token0);
        bytes memory packedCalls = AccountingPackedTestCodec.oneCall(accountingTokens, address(target), payload);
        bytes memory data = abi.encode(
            address(token0), address(token1), FEE, uint256(1), uint256(0), uint256(0), uint8(0), packedCalls
        );

        vm.expectRevert(MevBotOmniV2.InvalidCallbackCaller.selector);
        CallbackAuthorizationV3Pool(pool).triggerFlash(address(bot), data);
    }

    function testUniswapFlashCallbackRequiresExactInFlightRequestData() public {
        address pool = _installPool(UNISWAP_FACTORY, UNISWAP_INIT_HASH);
        vm.store(pool, bytes32(0), bytes32(uint256(1)));
        token0.mint(pool, 100);
        bytes memory payload = abi.encodeWithSelector(
            CallbackAuthorizationTarget.mintProfit.selector, address(token0), uint256(20)
        );
        address[] memory accountingTokens = new address[](1);
        accountingTokens[0] = address(token0);
        bytes memory packedCalls = AccountingPackedTestCodec.oneCall(accountingTokens, address(target), payload);

        vm.expectRevert(MevBotOmniV2.InvalidCallbackCaller.selector);
        bot.executeV3Flash(pool, address(token0), address(token1), FEE, 10, 0, 1, packedCalls);
    }

    function testUniswapFlashCallbackAcceptsMatchingInFlightRequest() public {
        address pool = _installPool(UNISWAP_FACTORY, UNISWAP_INIT_HASH);
        token0.mint(pool, 100);
        bytes memory payload = abi.encodeWithSelector(
            CallbackAuthorizationTarget.mintProfit.selector, address(token0), uint256(20)
        );
        address[] memory accountingTokens = new address[](1);
        accountingTokens[0] = address(token0);
        bytes memory packedCalls = AccountingPackedTestCodec.oneCall(accountingTokens, address(target), payload);

        bot.executeV3Flash(pool, address(token0), address(token1), FEE, 10, 0, 5, packedCalls);

        assertEq(token0.balanceOf(address(bot)), 20, "valid V3 flash route did not retain its profit");
        assertEq(token0.balanceOf(pool), 100, "valid V3 flash route did not repay principal");
    }

    function _installPool(address factory, bytes32 initCodeHash) internal returns (address pool) {
        (address sorted0, address sorted1) = address(token0) < address(token1)
            ? (address(token0), address(token1))
            : (address(token1), address(token0));
        bytes32 salt = keccak256(abi.encode(sorted0, sorted1, FEE));
        pool = address(uint160(uint256(keccak256(abi.encodePacked(hex"ff", factory, salt, initCodeHash)))));
        vm.etch(pool, type(CallbackAuthorizationV3Pool).runtimeCode);
    }
}
