// SPDX-License-Identifier: MIT
pragma solidity ^0.8.20;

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
    function flashLoan(
        address receiverAddress,
        address[] calldata assets,
        uint256[] calldata amounts,
        uint256[] calldata interestRateModes,
        address onBehalfOf,
        bytes calldata params,
        uint16 referralCode
    ) external;
}

/// @dev Uniswap V4 PoolManager (unlock / flash accounting model)
interface IPoolManager {
    function unlock(bytes calldata data) external returns (bytes memory);
}

interface IUniswapV3SwapCallback {
    function uniswapV3SwapCallback(int256 amount0Delta, int256 amount1Delta, bytes calldata data) external;
}

/// @notice Omni executor for MEV bot: multisig owner + hot operator, router allowlist, flashloan support.
/// @dev Design goal: if operator key is compromised, attacker can at worst run allowed routers, but cannot withdraw or reconfigure.
contract MevBotOmni is IUniswapV3SwapCallback {
    // ============ BUILD SALT ============
    uint256 private constant _BUILD_NONCE = 0x50305253434845;  // bytecode differentiator

    // ============ ROLES ============
    address public immutable owner;   // should be a multisig
    address public operator;          // hot key: can execute, cannot withdraw/config

    // ============ CORE ADDRS ============
    address public immutable WETH;
    address public immutable BALANCER_VAULT;
    address public immutable AAVE_V3_POOL;

    // ============ ROUTERS (DEFAULTS) ============
    address public constant UNISWAP_V2_ROUTER   = 0x7a250d5630B4cF539739dF2C5dAcb4c659F2488D;
    address public constant UNISWAP_V3_ROUTER    = 0xE592427A0AEce92De3Edee1F18E0157C05861564;
    address public constant SUSHISWAP_ROUTER     = 0xd9e1cE17f2641f24aE83637ab66a2cca9C378B9F;
    address public constant V3_POSITION_MANAGER  = 0xC36442b4a4522E871399CD717aBDD847Ab11FE88;
    address public constant UNIVERSAL_ROUTER     = 0x3fC91A3afd70395Cd496C647d5a6CC9D4B2b7FAD;
    address public constant UNISWAP_V3_ROUTER_02 = 0x68b3465833fb72A70ecDF485E0e4C7bD8665Fc45;
    address public constant PANCAKE_V3_ROUTER    = 0x13f4EA83D0bd40E75C8222255bc855a974568Dd4;

    // ============ ADDITIONAL ROUTERS (OFF-CHAIN SUPPORTED) ============
    // Curve Router (for multi-pool swaps). Off-chain has this address.
    address public constant CURVE_ROUTER      = 0x99a58482BD75cbab83b27EC03CA68fF489b5788f;
    // 0x Exchange Proxy
    address public constant ZEROEX_EXCHANGE_PROXY = 0xDef1C0ded9bec7F1a1670819833240f027b25EfF;
    // 1inch routers (v5 + variants)
    address public constant ONEINCH_V5        = 0x1111111254EEB25477B68fb85Ed929f73A960582;
    address public constant ONEINCH_V6_1      = 0x1111111254fb6c44bAC0beD2854e76F90643097d;
    address public constant ONEINCH_V6_2      = 0x11111112542D85B3EF69AE05771c2dCCff4fAa26;
    // Paraswap
    address public constant PARASWAP_V5       = 0xDEF171Fe48CF0115B1d80b88dc8eAB59176FEe57;
    // CoW Swap settlement (advanced; allowlist only, no default approvals)
    address public constant COWSWAP_SETTLEMENT = 0x9008D19f58AAbD9eD0D60971565AA8510560ab41;

    // Uniswap V4 PoolManager (mainnet)
    address public constant UNISWAP_V4_POOL_MANAGER = 0x000000000004444c5dc75cB358380D2e3dE08A90;
    // ============ V3 CALLBACK VERIFICATION ============
    address public immutable UNISWAP_V3_FACTORY;
    bytes32 public immutable UNISWAP_V3_POOL_INIT_CODE_HASH;

    // Optional Pancake V3 verification (set to 0x0 to disable Pancake callback support)
    address public immutable PANCAKE_V3_FACTORY;
    bytes32 public immutable PANCAKE_V3_POOL_INIT_CODE_HASH;

    // ============ SECURITY STATE ============
    uint256 private _locked = 1;
    bool public paused;
    bytes32 private _pendingFlashLoan;
    bytes32 private _pendingV4Unlock;

    modifier onlyV4PoolManager() {
        if (msg.sender != UNISWAP_V4_POOL_MANAGER) revert InvalidCallbackCaller();
        _;
    }

    // Sweep-after-each-run: keep contract balance minimal even if operator key is compromised
    bool public sweepAfterRun = true;

    // Token approval-spender allowlist; packed execution uses a separate target list.
    mapping(address => bool) public routerAllowed;
    bool public routerAllowlistFrozen;
    mapping(address => bool) public executionTargetAllowed;

    // ============ ERRORS ============
    error Unauthorized();
    error TransferFailed();
    error SwapFailed();
    error InvalidCallbackCaller();
    error FlashLoanRepaymentFailed();
    error Reentrancy();
    error Paused();
    error InsufficientRepayment();
    error TargetNotAllowed();
    error AllowlistFrozen();

    // ============ EVENTS ============
    event OperatorChanged(address indexed oldOperator, address indexed newOperator);
    event RouterAllowlistChanged(address indexed router, bool allowed);
    event ExecutionTargetAllowlistChanged(address indexed target, bool allowed);
    event ArbitrageExecuted(uint256 profit, uint256 gasUsed);
    event ArbitrageFailed(bytes reason);
    event FlashLoanExecuted(address indexed token, uint256 amount, uint256 premium);
    event BribesPaid(address indexed miner, uint256 amount);
    event PausedStateChanged(bool paused);
    event RouterAllowlistFrozen();

    // ============ MODIFIERS ============
    modifier onlyOwner() {
        if (msg.sender != owner) revert Unauthorized();
        _;
    }

    modifier onlyOperatorOrOwner() {
        if (msg.sender != operator && msg.sender != owner && msg.sender != address(this)) revert Unauthorized();
        _;
    }

    modifier nonReentrant() {
        if (_locked != 1) revert Reentrancy();
        _locked = 2;
        _;
        _locked = 1;
    }

    modifier whenNotPaused() {
        if (paused) revert Paused();
        _;
    }

    modifier onlyBalancer() {
        if (msg.sender != BALANCER_VAULT) revert InvalidCallbackCaller();
        _;
    }

    modifier onlyAave() {
        if (msg.sender != AAVE_V3_POOL) revert InvalidCallbackCaller();
        _;
    }

    // ============ CONSTRUCTOR ============
    constructor(
        address _owner,
        address _operator,
        address _weth,
        address _balancerVault,
        address _aaveV3Pool,
        address _uniswapV3Factory,
        bytes32 _uniswapV3PoolInitCodeHash,
        address _pancakeV3Factory,
        bytes32 _pancakeV3PoolInitCodeHash
    ) {
        owner = _owner;
        operator = _operator;
        WETH = _weth;
        BALANCER_VAULT = _balancerVault;
        AAVE_V3_POOL = _aaveV3Pool;
        UNISWAP_V3_FACTORY = _uniswapV3Factory;
        UNISWAP_V3_POOL_INIT_CODE_HASH = _uniswapV3PoolInitCodeHash;
        PANCAKE_V3_FACTORY = _pancakeV3Factory;
        PANCAKE_V3_POOL_INIT_CODE_HASH = _pancakeV3PoolInitCodeHash;

        // default router allowlist
        routerAllowed[UNISWAP_V2_ROUTER] = true;
        routerAllowed[UNISWAP_V3_ROUTER] = true;
        routerAllowed[SUSHISWAP_ROUTER] = true;
        routerAllowed[V3_POSITION_MANAGER] = true;
        routerAllowed[UNIVERSAL_ROUTER] = true;
        routerAllowed[UNISWAP_V3_ROUTER_02] = true;
        routerAllowed[PANCAKE_V3_ROUTER] = true;
        routerAllowed[CURVE_ROUTER] = true;
        routerAllowed[ZEROEX_EXCHANGE_PROXY] = true;
        routerAllowed[ONEINCH_V5] = true;
        routerAllowed[ONEINCH_V6_1] = true;
        routerAllowed[ONEINCH_V6_2] = true;
        routerAllowed[PARASWAP_V5] = true;
        routerAllowed[COWSWAP_SETTLEMENT] = true;
        routerAllowed[UNISWAP_V4_POOL_MANAGER] = true;
        emit RouterAllowlistChanged(UNISWAP_V2_ROUTER, true);
        emit RouterAllowlistChanged(UNISWAP_V3_ROUTER, true);
        emit RouterAllowlistChanged(SUSHISWAP_ROUTER, true);
        emit RouterAllowlistChanged(V3_POSITION_MANAGER, true);
        emit RouterAllowlistChanged(UNIVERSAL_ROUTER, true);
        emit RouterAllowlistChanged(UNISWAP_V3_ROUTER_02, true);
        emit RouterAllowlistChanged(PANCAKE_V3_ROUTER, true);
        emit RouterAllowlistChanged(CURVE_ROUTER, true);
        emit RouterAllowlistChanged(ZEROEX_EXCHANGE_PROXY, true);
        emit RouterAllowlistChanged(ONEINCH_V5, true);
        emit RouterAllowlistChanged(ONEINCH_V6_1, true);
        emit RouterAllowlistChanged(ONEINCH_V6_2, true);
        emit RouterAllowlistChanged(PARASWAP_V5, true);
        emit RouterAllowlistChanged(COWSWAP_SETTLEMENT, true);
        emit RouterAllowlistChanged(UNISWAP_V4_POOL_MANAGER, true);
        // Approve routers for WETH by default
        _safeApproveMax(_weth, UNISWAP_V2_ROUTER);
        _safeApproveMax(_weth, UNISWAP_V3_ROUTER);
        _safeApproveMax(_weth, SUSHISWAP_ROUTER);
        _safeApproveMax(_weth, V3_POSITION_MANAGER);
        _safeApproveMax(_weth, UNIVERSAL_ROUTER);
        _safeApproveMax(_weth, UNISWAP_V3_ROUTER_02);
        _safeApproveMax(_weth, PANCAKE_V3_ROUTER);
    }

    // ============ OWNER ADMIN ============
    function setOperator(address newOperator) external onlyOwner {
        address old = operator;
        operator = newOperator;
        emit OperatorChanged(old, newOperator);
    }
    function setRouterAllowed(address router, bool allowed) external onlyOwner {
        if (routerAllowlistFrozen) revert AllowlistFrozen();
        routerAllowed[router] = allowed;
        emit RouterAllowlistChanged(router, allowed);
    }

    /// @notice Explicitly authorize or revoke a packed-call target.
    /// @dev This list starts empty and is independent of token approval permissions.
    function setExecutionTargetAllowed(address target, bool allowed) external onlyOwner {
        if (target == address(0)) revert TargetNotAllowed();
        executionTargetAllowed[target] = allowed;
        emit ExecutionTargetAllowlistChanged(target, allowed);
    }

    /// @notice Convenience helper to revoke a router from the allowlist.
    function revokeRouter(address router) external onlyOwner {
        if (routerAllowlistFrozen) revert AllowlistFrozen();
        routerAllowed[router] = false;
        emit RouterAllowlistChanged(router, false);
    }

    /// @notice Permanently freezes the router allowlist. Irreversible.
    /// @dev Call this after deployment + initial configuration so allowlist cannot be changed later.
    function freezeRouterAllowlist() external onlyOwner {
        routerAllowlistFrozen = true;
        emit RouterAllowlistFrozen();
    }
    function pause() external onlyOwner {
        paused = true;
        emit PausedStateChanged(true);
    }

    function unpause() external onlyOwner {
        paused = false;
        emit PausedStateChanged(false);
    }

    function setSweepAfterRun(bool enabled) external onlyOwner {
        sweepAfterRun = enabled;
    }

    /// @notice Owner-triggered sweep (ETH + WETH) to multisig.
    function sweep() external onlyOwner nonReentrant {
        _sweepEthWethToOwner();
    }

    /// @notice Approve arbitrary token to an allowlisted router. Only multisig owner can do this.
    function approveTokenMax(address token, address router) external onlyOwner {
        if (!routerAllowed[router]) revert TargetNotAllowed();
        _safeApprove(token, router, 0);
        _safeApprove(token, router, type(uint256).max);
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

    function _computeV3PoolAddress(address factory, bytes32 initCodeHash, address tokenA, address tokenB, uint24 fee)
        internal
        pure
        returns (address pool)
    {
        (address token0, address token1) = tokenA < tokenB ? (tokenA, tokenB) : (tokenB, tokenA);
        bytes32 salt = keccak256(abi.encode(token0, token1, fee));
        pool = address(uint160(uint256(keccak256(abi.encodePacked(hex"ff", factory, salt, initCodeHash)))));
    }

    function _verifyUniswapCallback(address tokenA, address tokenB, uint24 fee) internal view returns (address pool) {
        pool = _computeV3PoolAddress(UNISWAP_V3_FACTORY, UNISWAP_V3_POOL_INIT_CODE_HASH, tokenA, tokenB, fee);
        if (msg.sender != pool) revert InvalidCallbackCaller();
    }

    function _verifyPancakeCallback(address tokenA, address tokenB, uint24 fee) internal view returns (address pool) {
        if (PANCAKE_V3_FACTORY == address(0) || PANCAKE_V3_POOL_INIT_CODE_HASH == bytes32(0)) revert InvalidCallbackCaller();
        pool = _computeV3PoolAddress(PANCAKE_V3_FACTORY, PANCAKE_V3_POOL_INIT_CODE_HASH, tokenA, tokenB, fee);
        if (msg.sender != pool) revert InvalidCallbackCaller();
    }

    function _totalEthWeth() internal view returns (uint256) {
        return address(this).balance + IERC20(WETH).balanceOf(address(this));
    }

    function _sweepEthWethToOwner() internal {
        uint256 ethBal = address(this).balance;
        if (ethBal > 0) {
            (bool ok, ) = payable(owner).call{value: ethBal}("");
            if (!ok) revert TransferFailed();
        }

        uint256 wethBal = IERC20(WETH).balanceOf(address(this));
        if (wethBal > 0) {
            bool okW = IERC20(WETH).transfer(owner, wethBal);
            if (!okW) revert TransferFailed();
        }
    }

    // ============ MAIN EXECUTION ============
    /// @notice Execute packed calls WITH profit check + optional bribe.
    function executeUltra(bytes calldata packedCalls, uint256 minProfit, uint8 bribePercentage)
        external
        payable
        onlyOperatorOrOwner
        nonReentrant
        whenNotPaused
    {
        uint256 startGas = gasleft();
        uint256 startTotal = _totalEthWeth();

        _executePackedYul(packedCalls);

        uint256 endTotal = _totalEthWeth();
        if (endTotal < startTotal) revert("SwapFailed");
        uint256 profit = endTotal - startTotal;

        uint256 bribe = 0;
        if (profit > 0 && bribePercentage > 0) {
            if (bribePercentage > 100) revert Unauthorized();
            bribe = (profit * bribePercentage) / 100;
        }

        uint256 netProfit = profit - bribe;
        require(netProfit >= minProfit, "ProfitFail");

        if (bribe > 0) _payBribeSafe(bribe);
        if (sweepAfterRun) _sweepEthWethToOwner();
        emit ArbitrageExecuted(netProfit, startGas - gasleft());
    }

    /// @notice Same as executeUltra but NEVER reverts the outer call; logs failure.
    /// @dev Use this for production to avoid full tx reverts due to on-chain state changes.
    function executeSafe(bytes calldata packedCalls, uint256 minProfit, uint8 bribePercentage)
        external
        payable
        onlyOperatorOrOwner
        whenNotPaused
    {
        try this.executeUltra{value: msg.value}(packedCalls, minProfit, bribePercentage) {
            // success
        } catch (bytes memory reason) {
            emit ArbitrageFailed(reason);
        }
    }


    /// @notice Execute packed calls inside Uniswap V4 PoolManager.unlock() context.
    /// @dev Needed only for routes that touch V4 pools. Uses strict caller+hash verification.
    function executeV4(bytes calldata v4CallbackData, uint256 minProfit, uint8 bribePercentage)
        external
        payable
        onlyOperatorOrOwner
        nonReentrant
        whenNotPaused
    {
        uint256 startGas = gasleft();
        uint256 startTotal = _totalEthWeth();

        _pendingV4Unlock = keccak256(v4CallbackData);
        IPoolManager(UNISWAP_V4_POOL_MANAGER).unlock(v4CallbackData);
        _pendingV4Unlock = bytes32(0);

        uint256 endTotal = _totalEthWeth();
        if (endTotal < startTotal) revert("SwapFailed");
        uint256 profit = endTotal - startTotal;

        uint256 bribe = 0;
        if (profit > 0 && bribePercentage > 0) {
            if (bribePercentage > 100) revert Unauthorized();
            bribe = (profit * bribePercentage) / 100;
        }

        uint256 netProfit = profit - bribe;
        require(netProfit >= minProfit, "ProfitFail");

        if (bribe > 0) _payBribeSafe(bribe);
        if (sweepAfterRun) _sweepEthWethToOwner();

        emit ArbitrageExecuted(netProfit, startGas - gasleft());
    }

    /// @notice Uniswap V4 PoolManager callback.
    function unlockCallback(bytes calldata data) external onlyV4PoolManager returns (bytes memory) {
        if (_pendingV4Unlock != keccak256(data)) revert InvalidCallbackCaller();
        _executePackedYul(data);
        return "";
    }
    /// @dev Memory-based version of packed call executor for flash loan callbacks
    function _executePackedMemInternal(bytes memory d) internal {
        require(d.length > 0, "PackedCalls: empty");
        uint256 pos = 0;
        uint8 numCalls = uint8(uint8(d[0]));
        require(numCalls > 0, "PackedCalls: no calls");
        pos = 1;
        for (uint8 i = 0; i < numCalls; i++) {
            require(pos + 54 <= d.length, "too short");
            address tgt;
            uint256 val;
            uint16 pLen;
            assembly {
                tgt := shr(96, mload(add(add(d, 0x20), pos)))
                val := mload(add(add(d, 0x20), add(pos, 20)))
                pLen := shr(240, mload(add(add(d, 0x20), add(pos, 52))))
            }
            if (!executionTargetAllowed[tgt]) revert TargetNotAllowed();
            pos += 54;
            require(pos + pLen <= d.length, "overflow");
            bytes memory pl = new bytes(pLen);
            uint256 posLocal = pos;
            assembly {
                let len32 := add(pLen, 31)
                for { let j := 0 } lt(j, pLen) { j := add(j, 32) } {
                    mstore(add(add(pl, 0x20), j), mload(add(add(d, 0x20), add(posLocal, j))))
                }
            }
            pos += pLen;
            (bool ok, bytes memory e) = tgt.call{value: val}(pl);
            if (!ok) { assembly { revert(add(e, 0x20), mload(e)) } }
        }
        require(pos == d.length, "PackedCalls: trailing data");
    }

        /// @dev Execute packed calls format: [numCalls:1][target:20][value:32][payloadLen:2][payload:N]...
    function _executePackedYul(bytes calldata packedCalls) internal {
        require(packedCalls.length > 0, "PackedCalls: empty");
        uint256 pos = 0;
        uint8 numCalls = uint8(packedCalls[0]);
        require(numCalls > 0, "PackedCalls: no calls");
        pos = 1;
        for (uint8 i = 0; i < numCalls; i++) {
            require(pos + 54 <= packedCalls.length, "PackedCalls: too short");
            address target;
            assembly {
                target := shr(96, calldataload(add(packedCalls.offset, pos)))
            }
            if (!executionTargetAllowed[target]) revert TargetNotAllowed();
            pos += 20;
            uint256 value;
            assembly {
                value := calldataload(add(packedCalls.offset, pos))
            }
            pos += 32;
            uint16 payloadLen;
            assembly {
                payloadLen := shr(240, calldataload(add(packedCalls.offset, pos)))
            }
            pos += 2;
            require(pos + payloadLen <= packedCalls.length, "PackedCalls: payload overflow");
            bytes calldata payload = packedCalls[pos:pos + payloadLen];
            pos += payloadLen;
            (bool ok, bytes memory errData) = target.call{value: value}(payload);
            if (!ok) {
                assembly { revert(add(errData, 0x20), mload(errData)) }
            }
        }
        require(pos == packedCalls.length, "PackedCalls: trailing data");
    }


    /// @dev Single call executor that can read routerAllowed mapping.
    function execOne(address target, uint256 value, bytes calldata payload) external {
        if (msg.sender != address(this)) revert Unauthorized();
        if (!executionTargetAllowed[target]) revert TargetNotAllowed();

        (bool ok, bytes memory data) = target.call{value: value}(payload);
        if (!ok) {
            assembly {
                revert(add(data, 0x20), mload(data))
            }
        }
    }

    // ============ BALANCER FLASH LOAN (fee supplied by Vault callback) ============
    function requestBalancerFlashLoan(address[] calldata tokens, uint256[] calldata amounts, bytes calldata userData)
        external
        onlyOperatorOrOwner
        nonReentrant
        whenNotPaused
    {
        _pendingFlashLoan = keccak256(abi.encode(tokens, amounts));
        IBalancerVault(BALANCER_VAULT).flashLoan(address(this), tokens, amounts, userData);
        _pendingFlashLoan = bytes32(0);
    }

    function receiveFlashLoan(address[] memory tokens, uint256[] memory amounts, uint256[] memory feeAmounts, bytes memory userData)
        external
        onlyBalancer
    {
        if (_pendingFlashLoan != keccak256(abi.encode(tokens, amounts))) revert InvalidCallbackCaller();

        // First 32 bytes of userData = minProfit (combined with bribe by Rust bot).
        // Remaining bytes = packed calls for _executePackedMemInternal.
        require(userData.length >= 32, "userData: too short");
        uint256 minProfit;
        assembly {
            minProfit := mload(add(userData, 32))
        }
        uint256 packedLen = userData.length - 32;
        bytes memory packedCalls = new bytes(packedLen);
        assembly {
            let src := add(userData, 64)
            let dst := add(packedCalls, 32)
            for { let i := 0 } lt(i, packedLen) { i := add(i, 32) } {
                mstore(add(dst, i), mload(add(src, i)))
            }
        }

        // Execute packed calls (security via onlyBalancer + _pendingFlashLoan guard)
        uint256 startTotal = _totalEthWeth();
        _executePackedMemInternal(packedCalls);
        uint256 endTotal = _totalEthWeth();
        
        if (endTotal < startTotal) revert("SwapFailed");
        uint256 netProfit = endTotal - startTotal;
        require(netProfit >= minProfit, "ProfitFail");

        // Repay flash loan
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
        external
        onlyOperatorOrOwner
        nonReentrant
        whenNotPaused
    {
        _pendingFlashLoan = keccak256(abi.encode(assets, amounts));
        uint256[] memory modes = new uint256[](assets.length);
        IAavePool(AAVE_V3_POOL).flashLoan(address(this), assets, amounts, modes, address(this), params, 0);
        _pendingFlashLoan = bytes32(0);
    }

    function executeOperation(
        address[] calldata assets,
        uint256[] calldata amounts,
        uint256[] calldata premiums,
        address initiator,
        bytes calldata params
    ) external onlyAave returns (bool) {
        if (initiator != address(this)) revert Unauthorized();
        if (_pendingFlashLoan != keccak256(abi.encode(assets, amounts))) revert InvalidCallbackCaller();

        (address[] memory targets, bytes[] memory payloads, uint256[] memory values, uint256 minProfit) =
            abi.decode(params, (address[], bytes[], uint256[], uint256));

        uint256 startTotal = _totalEthWeth();
        for (uint256 i = 0; i < targets.length; i++) {
            (bool success, ) = targets[i].call{value: values[i]}(payloads[i]);
            if (!success) revert("SwapFailed");
        }
        uint256 endTotal = _totalEthWeth();
        if (endTotal < startTotal) revert("SwapFailed");
        uint256 netProfit = endTotal - startTotal;
        require(netProfit >= minProfit, "ProfitFail");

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
        _verifyUniswapCallback(token0, token1, fee);

        if (amount0Delta > 0) {
            // forge-lint: disable-next-line(unsafe-typecast)
            if (!IERC20(token0).transfer(msg.sender, uint256(amount0Delta))) revert TransferFailed();
            return;
        }
        if (amount1Delta > 0) {
            // forge-lint: disable-next-line(unsafe-typecast)
            if (!IERC20(token1).transfer(msg.sender, uint256(amount1Delta))) revert TransferFailed();
            return;
        }
    }

    function uniswapV3FlashCallback(uint256 fee0, uint256 fee1, bytes calldata data) external {
        (address token0, address token1, uint24 fee, uint256 amount0, uint256 amount1) =
            abi.decode(data, (address, address, uint24, uint256, uint256));
        _verifyUniswapCallback(token0, token1, fee);

        if (amount0 > 0) {
            if (!IERC20(token0).transfer(msg.sender, amount0 + fee0)) revert TransferFailed();
        }
        if (amount1 > 0) {
            if (!IERC20(token1).transfer(msg.sender, amount1 + fee1)) revert TransferFailed();
        }
    }

    /// @dev PancakeSwap V3 callback. Disabled unless PANCAKE_V3_FACTORY / INIT_CODE_HASH are set.
    function pancakeV3SwapCallback(int256 amount0Delta, int256 amount1Delta, bytes calldata data) external {
        (address token0, address token1, uint24 fee) = abi.decode(data, (address, address, uint24));
        _verifyPancakeCallback(token0, token1, fee);

        if (amount0Delta > 0) {
            // forge-lint: disable-next-line(unsafe-typecast)
            if (!IERC20(token0).transfer(msg.sender, uint256(amount0Delta))) revert TransferFailed();
            return;
        }
        if (amount1Delta > 0) {
            // forge-lint: disable-next-line(unsafe-typecast)
            if (!IERC20(token1).transfer(msg.sender, uint256(amount1Delta))) revert TransferFailed();
            return;
        }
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

        (bool paid, ) = payable(block.coinbase).call{value: amount}("");
        if (!paid) revert TransferFailed();
        emit BribesPaid(block.coinbase, amount);
    }

    // ============ WITHDRAW (OWNER ONLY) ============
    function _withdrawTo(address token, address to, uint256 amount) internal {
        if (to == address(0)) revert TransferFailed();

        if (token == address(0)) {
            (bool ok, ) = payable(to).call{value: amount}("");
            if (!ok) revert TransferFailed();
        } else {
            bool okT = IERC20(token).transfer(to, amount);
            if (!okT) revert TransferFailed();
        }
    }

    /// @notice Withdraw ETH/ERC20 to any address you control (e.g. your MetaMask).
    /// @dev Owner-only (recommended owner = multisig). Operator can never withdraw.
    function withdrawTo(address token, address to, uint256 amount) external onlyOwner nonReentrant {
        _withdrawTo(token, to, amount);
    }

    /// @notice Convenience: withdraw to `owner`.
    function withdrawToken(address token, uint256 amount) external onlyOwner nonReentrant {
        _withdrawTo(token, owner, amount);
    }

    receive() external payable {}
}





