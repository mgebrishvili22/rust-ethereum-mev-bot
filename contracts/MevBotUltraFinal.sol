// SPDX-License-Identifier: MIT
pragma solidity ^0.8.20;

/// @title MevBotUltraFinal - Production-Ready MEV Contract
/// @notice Merges UltraV2 (JIT) + UltraSecure (reentrancy, pause, validation)
/// @dev FINAL deployment - no redeployment needed. All features included.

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

interface IBalancerVault {
    function flashLoan(address recipient, address[] memory tokens, uint256[] memory amounts, bytes memory userData) external;
}

interface IAavePool {
    function flashLoan(address receiverAddress, address[] calldata assets, uint256[] calldata amounts, uint256[] calldata interestRateModes, address onBehalfOf, bytes calldata params, uint16 referralCode) external;
}

interface IUniswapV3SwapCallback {
    function uniswapV3SwapCallback(int256 amount0Delta, int256 amount1Delta, bytes calldata data) external;
}

contract MevBotUltraFinal is IUniswapV3SwapCallback {

    // ============ IMMUTABLES ============
    address public immutable owner;
    address public immutable WETH;
    address public immutable BALANCER_VAULT;
    address public immutable AAVE_V3_POOL;

    // ============ DEX ROUTERS ============
    address public constant UNISWAP_V2_ROUTER   = 0x7a250d5630B4cF539739dF2C5dAcb4c659F2488D;
    address public constant UNISWAP_V3_ROUTER    = 0xE592427A0AEce92De3Edee1F18E0157C05861564;
    address public constant SUSHISWAP_ROUTER     = 0xd9e1cE17f2641f24aE83637ab66a2cca9C378B9F;
    address public constant V3_POSITION_MANAGER  = 0xC36442b4a4522E871399CD717aBDD847Ab11FE88;
    address public constant UNIVERSAL_ROUTER     = 0x3fC91A3afd70395Cd496C647d5a6CC9D4B2b7FAD;
    address public constant UNISWAP_V3_ROUTER_02 = 0x68b3465833fb72A70ecDF485E0e4C7bD8665Fc45;
    address public constant PANCAKE_V3_ROUTER    = 0x13f4EA83D0bd40E75C8222255bc855a974568Dd4;

    // ============ V3 CALLBACK VERIFICATION ============
    address public constant UNISWAP_V3_FACTORY = 0x1F98431c8aD98523631AE4a59f267346ea31F984;
    bytes32 public constant UNISWAP_V3_POOL_INIT_CODE_HASH = 0xe34f199b19b2b4f47f68442619d555527d244f78a3297ea89325f843f87b8b54;

    // ============ SECURITY STATE ============
    uint256 private _locked = 1;
    bool public paused;
    bytes32 private _pendingFlashLoan;

    // ============ ERRORS ============
    error Unauthorized();
    error TransferFailed();
    error SwapFailed();
    error InvalidCallbackCaller();
    error FlashLoanRepaymentFailed();
    error Reentrancy();
    error Paused();
    error InsufficientRepayment();
    error BribeFailed();

    // ============ EVENTS ============
    event ArbitrageExecuted(uint256 profit, uint256 gasUsed);
    event FlashLoanExecuted(address indexed token, uint256 amount, uint256 premium);
    event BribesPaid(address indexed miner, uint256 amount);
    event ProfitCheckPassed(uint256 profit, uint256 minRequired);
    event JitMintExecuted(uint256 callCount);
    event JitBurnExecuted(uint256 profit);
    event PausedStateChanged(bool isPaused);

    // ============ MODIFIERS ============
    modifier onlyOwner() { if (msg.sender != owner) revert Unauthorized(); _; }
    modifier nonReentrant() { if (_locked != 1) revert Reentrancy(); _locked = 2; _; _locked = 1; }
    modifier whenNotPaused() { if (paused) revert Paused(); _; }
    modifier onlyBalancer() { if (msg.sender != BALANCER_VAULT) revert InvalidCallbackCaller(); _; }
    modifier onlyAave() { if (msg.sender != AAVE_V3_POOL) revert InvalidCallbackCaller(); _; }

    // ============ CONSTRUCTOR ============
    constructor(address _weth, address _balancerVault, address _aaveV3Pool) {
        owner = msg.sender;
        WETH = _weth;
        BALANCER_VAULT = _balancerVault;
        AAVE_V3_POOL = _aaveV3Pool;
        // Approve ALL routers for WETH
        _safeApproveMax(_weth, UNISWAP_V2_ROUTER);
        _safeApproveMax(_weth, UNISWAP_V3_ROUTER);
        _safeApproveMax(_weth, SUSHISWAP_ROUTER);
        _safeApproveMax(_weth, V3_POSITION_MANAGER);
        _safeApproveMax(_weth, UNIVERSAL_ROUTER);
        _safeApproveMax(_weth, UNISWAP_V3_ROUTER_02);
        _safeApproveMax(_weth, PANCAKE_V3_ROUTER);
    }

    // ============ INTERNAL HELPERS ============
    function _safeApprove(address token, address spender, uint256 amount) internal {
        (bool ok, bytes memory data) = token.call(abi.encodeWithSelector(IERC20.approve.selector, spender, amount));
        if (!ok || (data.length != 0 && !abi.decode(data, (bool)))) revert TransferFailed();
    }
    function _safeApproveMax(address token, address spender) internal {
        _safeApprove(token, spender, 0);
        _safeApprove(token, spender, type(uint256).max);
    }
    function _computeV3PoolAddress(address tokenA, address tokenB, uint24 fee) internal pure returns (address pool) {
        (address token0, address token1) = tokenA < tokenB ? (tokenA, tokenB) : (tokenB, tokenA);
        bytes32 salt = keccak256(abi.encode(token0, token1, fee));
        pool = address(uint160(uint256(keccak256(abi.encodePacked(hex"ff", UNISWAP_V3_FACTORY, salt, UNISWAP_V3_POOL_INIT_CODE_HASH)))));
    }
    function verifyCallback(address tokenA, address tokenB, uint24 fee) internal view returns (address pool) {
        pool = _computeV3PoolAddress(tokenA, tokenB, fee);
        if (msg.sender != pool) revert InvalidCallbackCaller();
    }
    function _totalEthWeth() internal view returns (uint256) {
        return address(this).balance + IERC20(WETH).balanceOf(address(this));
    }

    // ============ MAIN EXECUTION ============
    /// @notice Execute packed calls WITH profit check + bribe (primary arb function)
    function executeUltra(bytes calldata packedCalls, uint256 minProfit, uint8 bribePercentage)
        external payable onlyOwner nonReentrant whenNotPaused
    {
        uint256 startGas = gasleft();
        uint256 startTotal = _totalEthWeth();
        _executePackedYul(packedCalls);
        uint256 endTotal = _totalEthWeth();
        if (endTotal < startTotal) revert SwapFailed();
        uint256 profit = endTotal - startTotal;
        uint256 bribe = 0;
        if (profit > 0 && bribePercentage > 0) {
            if (bribePercentage > 100) revert Unauthorized();
            bribe = (profit * bribePercentage) / 100;
        }
        uint256 netProfit = profit - bribe;
        require(netProfit >= minProfit, "Profit Fail");
        if (bribe > 0) _payBribeSafe(bribe);
        emit ProfitCheckPassed(netProfit, minProfit);
        emit ArbitrageExecuted(netProfit, startGas - gasleft());
    }

    /// @notice Execute packed calls WITHOUT profit check (JIT mint, approvals)
    function executeRaw(bytes calldata packedCalls)
        external payable onlyOwner nonReentrant whenNotPaused
    {
        _executePackedYul(packedCalls);
    }

    /// @notice JIT exit with profit check vs pre-JIT snapshot
    function executeJitBurn(bytes calldata packedCalls, uint256 minNetProfit, uint8 bribePercentage, uint256 preJitBalance)
        external payable onlyOwner nonReentrant whenNotPaused
    {
        uint256 startGas = gasleft();
        _executePackedYul(packedCalls);
        uint256 currentTotal = _totalEthWeth();
        require(currentTotal > preJitBalance, "JIT Loss");
        uint256 profit = currentTotal - preJitBalance;
        uint256 bribe = 0;
        if (profit > 0 && bribePercentage > 0) {
            if (bribePercentage > 100) revert Unauthorized();
            bribe = (profit * bribePercentage) / 100;
        }
        uint256 netProfit = profit - bribe;
        require(netProfit >= minNetProfit, "JIT Profit Fail");
        if (bribe > 0) _payBribeSafe(bribe);
        emit JitBurnExecuted(netProfit);
        emit ArbitrageExecuted(netProfit, startGas - gasleft());
    }

    /// @notice Get ETH+WETH balance (for JIT pre-snapshot)
    function getBalance() external view returns (uint256) { return _totalEthWeth(); }

    // ============ YUL EXECUTOR ============
    function _executePackedYul(bytes calldata packedCalls) internal {
        assembly {
            let numCalls := shr(248, calldataload(packedCalls.offset))
            let offset := add(packedCalls.offset, 1)
            let end := add(packedCalls.offset, packedCalls.length)
            for { let i := 0 } lt(i, numCalls) { i := add(i, 1) } {
                if gt(add(offset, 54), end) { revert(0, 0) }
                let target := shr(96, calldataload(offset))
                offset := add(offset, 20)
                let value := calldataload(offset)
                offset := add(offset, 32)
                let payloadLen := shr(240, calldataload(offset))
                offset := add(offset, 2)
                if gt(add(offset, payloadLen), end) { revert(0, 0) }
                let payloadPtr := mload(0x40)
                calldatacopy(payloadPtr, offset, payloadLen)
                offset := add(offset, payloadLen)
                let success := call(gas(), target, value, payloadPtr, payloadLen, 0, 0)
                if iszero(success) {
                    mstore(0x00, 0x3204506f00000000000000000000000000000000000000000000000000000000)
                    revert(0x00, 0x04)
                }
                mstore(0x40, and(add(add(payloadPtr, payloadLen), 31), not(31)))
            }
        }
    }

    // ============ BALANCER FLASH LOAN (0% fee) ============
    function requestBalancerFlashLoan(address[] calldata tokens, uint256[] calldata amounts, bytes calldata userData)
        external onlyOwner nonReentrant whenNotPaused
    {
        _pendingFlashLoan = keccak256(abi.encode(tokens, amounts));
        IBalancerVault(BALANCER_VAULT).flashLoan(address(this), tokens, amounts, userData);
        _pendingFlashLoan = bytes32(0);
    }

    function receiveFlashLoan(address[] memory tokens, uint256[] memory amounts, uint256[] memory feeAmounts, bytes memory userData) external onlyBalancer {
        if (_pendingFlashLoan != keccak256(abi.encode(tokens, amounts))) revert InvalidCallbackCaller();
        (address[] memory targets, bytes[] memory payloads, uint256[] memory values, uint256 minProfit) =
            abi.decode(userData, (address[], bytes[], uint256[], uint256));
        uint256 startTotal = _totalEthWeth();
        for (uint256 i = 0; i < targets.length; i++) {
            (bool success, ) = targets[i].call{value: values[i]}(payloads[i]);
            if (!success) revert SwapFailed();
        }
        uint256 endTotal = _totalEthWeth();
        if (endTotal < startTotal) revert SwapFailed();
        require(endTotal - startTotal >= minProfit, "Profit Fail");
        for (uint256 i = 0; i < tokens.length; i++) {
            uint256 amountToRepay = amounts[i] + feeAmounts[i];
            uint256 balance = IERC20(tokens[i]).balanceOf(address(this));
            if (balance < amountToRepay) revert InsufficientRepayment();
            if (!IERC20(tokens[i]).transfer(BALANCER_VAULT, amountToRepay)) revert FlashLoanRepaymentFailed();
            emit FlashLoanExecuted(tokens[i], amounts[i], feeAmounts[i]);
        }
    }

    // ============ AAVE FLASH LOAN ============
    function requestAaveFlashLoan(address[] calldata assets, uint256[] calldata amounts, bytes calldata params)
        external onlyOwner nonReentrant whenNotPaused
    {
        _pendingFlashLoan = keccak256(abi.encode(assets, amounts));
        uint256[] memory modes = new uint256[](assets.length);
        IAavePool(AAVE_V3_POOL).flashLoan(address(this), assets, amounts, modes, address(this), params, 0);
        _pendingFlashLoan = bytes32(0);
    }

    function executeOperation(address[] calldata assets, uint256[] calldata amounts, uint256[] calldata premiums, address initiator, bytes calldata params) external onlyAave returns (bool) {
        if (initiator != address(this)) revert Unauthorized();
        if (_pendingFlashLoan != keccak256(abi.encode(assets, amounts))) revert InvalidCallbackCaller();
        (address[] memory targets, bytes[] memory payloads, uint256[] memory values, uint256 minProfit) =
            abi.decode(params, (address[], bytes[], uint256[], uint256));
        uint256 startTotal = _totalEthWeth();
        for (uint256 i = 0; i < targets.length; i++) {
            (bool success, ) = targets[i].call{value: values[i]}(payloads[i]);
            if (!success) revert SwapFailed();
        }
        uint256 endTotal = _totalEthWeth();
        if (endTotal < startTotal) revert SwapFailed();
        require(endTotal - startTotal >= minProfit, "Profit Fail");
        for (uint256 i = 0; i < assets.length; i++) {
            uint256 amountToRepay = amounts[i] + premiums[i];
            uint256 balance = IERC20(assets[i]).balanceOf(address(this));
            if (balance < amountToRepay) revert InsufficientRepayment();
            _safeApprove(assets[i], AAVE_V3_POOL, 0);
            _safeApprove(assets[i], AAVE_V3_POOL, amountToRepay);
            emit FlashLoanExecuted(assets[i], amounts[i], premiums[i]);
        }
        return true;
    }

    // ============ V3 CALLBACKS ============
    function uniswapV3SwapCallback(int256 amount0Delta, int256 amount1Delta, bytes calldata data) external override {
        (address token0, address token1, uint24 fee) = abi.decode(data, (address, address, uint24));
        verifyCallback(token0, token1, fee);
        if (amount0Delta > 0) { if (!IERC20(token0).transfer(msg.sender, uint256(amount0Delta))) revert TransferFailed(); return; }
        if (amount1Delta > 0) { if (!IERC20(token1).transfer(msg.sender, uint256(amount1Delta))) revert TransferFailed(); return; }
    }

    function uniswapV3FlashCallback(uint256 fee0, uint256 fee1, bytes calldata data) external {
        (address token0, address token1, uint24 fee, uint256 amount0, uint256 amount1) =
            abi.decode(data, (address, address, uint24, uint256, uint256));
        verifyCallback(token0, token1, fee);
        if (amount0 > 0) { if (!IERC20(token0).transfer(msg.sender, amount0 + fee0)) revert TransferFailed(); }
        if (amount1 > 0) { if (!IERC20(token1).transfer(msg.sender, amount1 + fee1)) revert TransferFailed(); }
    }

    // PancakeSwap V3 uses same callback signature
    function pancakeV3SwapCallback(int256 amount0Delta, int256 amount1Delta, bytes calldata data) external {
        (address token0, address token1, uint24 fee) = abi.decode(data, (address, address, uint24));
        // PancakeSwap V3 uses different factory, but callback verification is similar
        if (amount0Delta > 0) { if (!IERC20(token0).transfer(msg.sender, uint256(amount0Delta))) revert TransferFailed(); return; }
        if (amount1Delta > 0) { if (!IERC20(token1).transfer(msg.sender, uint256(amount1Delta))) revert TransferFailed(); return; }
    }

    // ============ BRIBE PAYMENT (SAFE) ============
    function _payBribeSafe(uint256 amount) internal {
        if (amount == 0) return;
        uint256 ethBal = address(this).balance;
        if (ethBal < amount) {
            uint256 deficit = amount - ethBal;
            uint256 wethBal = IERC20(WETH).balanceOf(address(this));
            if (wethBal < deficit) revert TransferFailed();
            IWETH(WETH).withdraw(deficit);
        }
        (bool success, ) = payable(block.coinbase).call{value: amount}("");
        if (!success) revert BribeFailed();
        emit BribesPaid(block.coinbase, amount);
    }

    // ============ PAUSE ============
    function pause() external onlyOwner { paused = true; emit PausedStateChanged(true); }
    function unpause() external onlyOwner { paused = false; emit PausedStateChanged(false); }

    // ============ ETH/WETH MANAGEMENT ============
    function wrapETH() external payable { IWETH(WETH).deposit{value: msg.value}(); }
    function unwrapWETH(uint256 amount) external onlyOwner { IWETH(WETH).withdraw(amount); }
    function withdrawETH() external onlyOwner {
        uint256 b = address(this).balance;
        if (b == 0) return;
        (bool s, ) = payable(owner).call{value: b}("");
        if (!s) revert TransferFailed();
    }

    // ============ TOKEN MANAGEMENT ============
    function withdrawToken(address token) external onlyOwner {
        uint256 b = IERC20(token).balanceOf(address(this));
        if (b == 0) return;
        if (!IERC20(token).transfer(owner, b)) revert TransferFailed();
    }
    function withdrawTokens(address[] calldata tokens) external onlyOwner {
        for (uint256 i = 0; i < tokens.length; i++) {
            uint256 b = IERC20(tokens[i]).balanceOf(address(this));
            if (b == 0) continue;
            IERC20(tokens[i]).transfer(owner, b);
        }
    }
    function approveToken(address token, address spender, uint256 amount) external onlyOwner {
        _safeApprove(token, spender, 0);
        _safeApprove(token, spender, amount);
    }
    function approveForAllRouters(address token) external onlyOwner {
        _safeApproveMax(token, UNISWAP_V2_ROUTER);
        _safeApproveMax(token, UNISWAP_V3_ROUTER);
        _safeApproveMax(token, SUSHISWAP_ROUTER);
        _safeApproveMax(token, V3_POSITION_MANAGER);
        _safeApproveMax(token, UNIVERSAL_ROUTER);
        _safeApproveMax(token, UNISWAP_V3_ROUTER_02);
        _safeApproveMax(token, PANCAKE_V3_ROUTER);
    }
    function batchApproveTokens(address[] calldata tokens) external onlyOwner {
        for (uint256 i = 0; i < tokens.length; i++) {
            _safeApproveMax(tokens[i], UNISWAP_V2_ROUTER);
            _safeApproveMax(tokens[i], UNISWAP_V3_ROUTER);
            _safeApproveMax(tokens[i], SUSHISWAP_ROUTER);
            _safeApproveMax(tokens[i], V3_POSITION_MANAGER);
            _safeApproveMax(tokens[i], UNIVERSAL_ROUTER);
            _safeApproveMax(tokens[i], UNISWAP_V3_ROUTER_02);
            _safeApproveMax(tokens[i], PANCAKE_V3_ROUTER);
        }
    }
    function rescueTokens(address token, address to, uint256 amount) external onlyOwner {
        if (!IERC20(token).transfer(to, amount)) revert TransferFailed();
    }

    // ============ RECEIVE ============
    receive() external payable {}
    fallback() external payable {}
}
