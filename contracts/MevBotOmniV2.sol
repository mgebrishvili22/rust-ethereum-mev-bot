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
/// PoolKey/params structs + state-changing fns needed for delta-aware JIT liquidity.
struct V4PoolKey {
    address currency0;
    address currency1;
    uint24 fee;
    int24 tickSpacing;
    address hooks;
}
struct V4ModifyLiquidityParams {
    int24 tickLower;
    int24 tickUpper;
    int256 liquidityDelta;
    bytes32 salt;
}
struct V4SwapParams {
    bool zeroForOne;
    int256 amountSpecified; // negative = exact input
    uint160 sqrtPriceLimitX96;
}
interface IPoolManager {
    function unlock(bytes calldata data) external returns (bytes memory);
    /// returns BalanceDelta callerDelta, BalanceDelta feesAccrued (both packed int256:
    /// amount0 = int128(delta >> 128), amount1 = int128(delta)).
    function modifyLiquidity(V4PoolKey calldata key, V4ModifyLiquidityParams calldata params, bytes calldata hookData)
        external returns (int256 callerDelta, int256 feesAccrued);
    function swap(V4PoolKey calldata key, V4SwapParams calldata params, bytes calldata hookData)
        external returns (int256 delta);
    function sync(address currency) external;
    function settle() external payable returns (uint256);
    function take(address currency, address to, uint256 amount) external;
}

interface IUniswapV3SwapCallback {
    function uniswapV3SwapCallback(int256 amount0Delta, int256 amount1Delta, bytes calldata data) external;
}

/// @dev Uniswap V3 pool flash() entrypoint
interface IUniswapV3PoolFlash {
    function flash(address recipient, uint256 amount0, uint256 amount1, bytes calldata data) external;
}

/// @dev Uniswap V3 (and Pancake V3) pool liquidity ops for JIT. mint() invokes
/// uniswapV3MintCallback / pancakeV3MintCallback to pull the owed tokens.
interface IUniswapV3PoolJIT {
    function mint(address recipient, int24 tickLower, int24 tickUpper, uint128 amount, bytes calldata data)
        external returns (uint256 amount0, uint256 amount1);
    function burn(int24 tickLower, int24 tickUpper, uint128 amount)
        external returns (uint256 amount0, uint256 amount1);
    function collect(address recipient, int24 tickLower, int24 tickUpper, uint128 amount0Requested, uint128 amount1Requested)
        external returns (uint128 amount0, uint128 amount1);
    function token0() external view returns (address);
    function token1() external view returns (address);
}

/// @dev Uniswap V2 pair swap (flash swap when data.length > 0)
interface IUniswapV2Pair {
    function swap(uint256 amount0Out, uint256 amount1Out, address to, bytes calldata data) external;
    function token0() external view returns (address);
    function token1() external view returns (address);
}

/// @dev MakerDAO DSS-Flash (ERC-3156): mints DAI from thin air, ~0 fee, returns it on callback.
interface IDssFlash {
    function flashLoan(address receiver, address token, uint256 amount, bytes calldata data) external returns (bool);
    function maxFlashLoan(address token) external view returns (uint256);
}

/// @dev Morpho Blue flash loan: per-token, 0 fee.
interface IMorpho {
    function flashLoan(address token, uint256 assets, bytes calldata data) external;
}

interface IMevBotOmniV2PackedExecutor {
    function execOne(address target, uint256 value, bytes calldata payload) external;
}

interface IMevBotOmniV2ExecutionModule {
    function snapshotAccountingTokens(address[] calldata tokens, address borrowToken) external;
    function assertNoAccountingTokenLoss(address borrowToken, address weth) external;
    function executePackedMemory(bytes calldata data, address borrowToken) external;
    function executePackedYul(bytes calldata packedCalls) external;
    function unlockCallback(bytes calldata data) external returns (bytes memory);
}

/// @dev Immutable implementation deployed by OmniV2 and called with DELEGATECALL.
/// It keeps the executor's hot-path decoder and transient accounting logic below EIP-170.
contract MevBotOmniV2ExecutionModule {
    address private constant UNISWAP_V4_POOL_MANAGER = 0x000000000004444c5dc75cB358380D2e3dE08A90;
    uint256 private constant MAX_ACCOUNTING_TOKENS = 16;
    uint8 private constant ACCOUNTED_PACKED_CALLS_VERSION = 0xA2;
    bytes32 private constant ACCOUNTING_COUNT_SLOT = keccak256("MevBotOmniV2.accounting.count");
    bytes32 private constant ACCOUNTING_TOKEN_SLOT_PREFIX = keccak256("MevBotOmniV2.accounting.token");
    bytes32 private constant ACCOUNTING_BALANCE_SLOT_PREFIX = keccak256("MevBotOmniV2.accounting.balance");

    error PackedCallsInvalid();
    error AccountingTokenPathInvalid();
    error AccountingTokenLoss(address token, uint256 baseline, uint256 finalBalance);
    error InvalidCallbackCaller();
    error TransferFailed();
    error SwapFailed();

    function snapshotAccountingTokens(address[] calldata tokens, address borrowToken) external {
        address[] memory tokenList = tokens;
        _snapshotAccountingTokens(tokenList, borrowToken);
    }

    function assertNoAccountingTokenLoss(address borrowToken, address weth) external {
        _assertNoAccountingTokenLoss(borrowToken, weth);
    }

    function executePackedMemory(bytes calldata data, address borrowToken) external {
        _executePackedMemory(data, borrowToken);
    }

    function _executePackedMemory(bytes calldata data, address borrowToken) private {
        if (data.length < 3 || uint8(data[0]) != ACCOUNTED_PACKED_CALLS_VERSION) {
            revert PackedCallsInvalid();
        }
        uint8 tokenCount = uint8(data[1]);
        if (tokenCount == 0 || tokenCount > MAX_ACCOUNTING_TOKENS) revert AccountingTokenPathInvalid();

        uint256 pos = 2;
        if (pos + uint256(tokenCount) * 20 >= data.length) revert PackedCallsInvalid();
        address[] memory tokens = new address[](tokenCount);
        for (uint256 i = 0; i < tokenCount; i++) {
            address token;
            assembly { token := shr(96, calldataload(add(data.offset, pos))) }
            tokens[i] = token;
            pos += 20;
        }
        _snapshotAccountingTokens(tokens, borrowToken);

        uint8 callCount = uint8(data[pos]);
        if (callCount == 0) revert PackedCallsInvalid();
        pos += 1;
        for (uint256 i = 0; i < callCount; i++) {
            if (pos + 54 > data.length) revert PackedCallsInvalid();
            address target;
            uint256 value;
            uint16 payloadLength;
            assembly {
                target := shr(96, calldataload(add(data.offset, pos)))
                value := calldataload(add(add(data.offset, pos), 20))
                payloadLength := shr(240, calldataload(add(add(data.offset, pos), 52)))
            }
            pos += 54;
            if (pos + payloadLength > data.length) revert PackedCallsInvalid();
            bytes calldata payload = data[pos:pos + payloadLength];
            pos += payloadLength;
            _dispatch(target, value, payload);
        }
        if (pos != data.length) revert PackedCallsInvalid();
    }

    function executePackedYul(bytes calldata packedCalls) external {
        _executePackedYul(packedCalls);
    }

    function _executePackedYul(bytes calldata packedCalls) private {
        if (packedCalls.length == 0) revert PackedCallsInvalid();
        uint8 callCount = uint8(packedCalls[0]);
        if (callCount == 0) revert PackedCallsInvalid();
        uint256 pos = 1;
        for (uint256 i = 0; i < callCount; i++) {
            if (pos + 54 > packedCalls.length) revert PackedCallsInvalid();
            address target;
            uint256 value;
            uint16 payloadLength;
            assembly {
                target := shr(96, calldataload(add(packedCalls.offset, pos)))
                value := calldataload(add(add(packedCalls.offset, pos), 20))
                payloadLength := shr(240, calldataload(add(add(packedCalls.offset, pos), 52)))
            }
            pos += 54;
            if (pos + payloadLength > packedCalls.length) revert PackedCallsInvalid();
            bytes calldata payload = packedCalls[pos:pos + payloadLength];
            pos += payloadLength;
            _dispatch(target, value, payload);
        }
        if (pos != packedCalls.length) revert PackedCallsInvalid();
    }

    function unlockCallback(bytes calldata data) external returns (bytes memory) {
        bytes32 expectedHash;
        uint256 mode;
        assembly { expectedHash := tload(3) mode := tload(7) }
        if (expectedHash != keccak256(data)) revert InvalidCallbackCaller();

        if (mode == 1) {
            (V4PoolKey memory key, V4ModifyLiquidityParams memory params) =
                abi.decode(data, (V4PoolKey, V4ModifyLiquidityParams));
            (int256 callerDelta, ) = IPoolManager(UNISWAP_V4_POOL_MANAGER).modifyLiquidity(key, params, "");
            int128 delta0;
            int128 delta1;
            assembly { delta0 := sar(128, callerDelta) delta1 := signextend(15, callerDelta) }
            _resolveDelta(key.currency0, delta0);
            _resolveDelta(key.currency1, delta1);
            return "";
        }
        if (mode == 3) {
            (V4PoolKey memory key, bool zeroForOne, uint128 amountIn, uint256 minOut) =
                abi.decode(data, (V4PoolKey, bool, uint128, uint256));
            uint160 sqrtPriceLimitX96 = zeroForOne
                ? uint160(4295128740)
                : uint160(1461446703485210103287273052203988822378723970341);
            int256 delta = IPoolManager(UNISWAP_V4_POOL_MANAGER).swap(
                key,
                V4SwapParams({
                    zeroForOne: zeroForOne,
                    amountSpecified: -int256(uint256(amountIn)),
                    sqrtPriceLimitX96: sqrtPriceLimitX96
                }),
                ""
            );
            int128 delta0;
            int128 delta1;
            assembly { delta0 := sar(128, delta) delta1 := signextend(15, delta) }
            _resolveDelta(key.currency0, delta0);
            _resolveDelta(key.currency1, delta1);
            int128 outputDelta = zeroForOne ? delta1 : delta0;
            if (outputDelta <= 0 || uint256(uint128(outputDelta)) < minOut) revert SwapFailed();
            return "";
        }
        if (mode == 4) {
            address borrowToken;
            assembly { borrowToken := tload(6) }
            _executePackedMemory(data, borrowToken);
            return "";
        }
        _executePackedYul(data);
        return "";
    }

    function _resolveDelta(address currency, int128 delta) private {
        if (delta < 0) {
            uint256 amount = uint256(uint128(-delta));
            if (currency == address(0)) {
                IPoolManager(UNISWAP_V4_POOL_MANAGER).settle{value: amount}();
            } else {
                IPoolManager(UNISWAP_V4_POOL_MANAGER).sync(currency);
                if (!IERC20(currency).transfer(UNISWAP_V4_POOL_MANAGER, amount)) revert TransferFailed();
                IPoolManager(UNISWAP_V4_POOL_MANAGER).settle();
            }
        } else if (delta > 0) {
            IPoolManager(UNISWAP_V4_POOL_MANAGER).take(currency, address(this), uint256(uint128(delta)));
        }
    }

    function _snapshotAccountingTokens(address[] memory tokens, address borrowToken) private {
        if (tokens.length == 0 || tokens.length > MAX_ACCOUNTING_TOKENS) revert AccountingTokenPathInvalid();
        bytes32 countSlot = ACCOUNTING_COUNT_SLOT;
        uint256 existingCount;
        assembly { existingCount := tload(countSlot) }
        if (existingCount != 0) return;

        bool includesBorrowToken;
        for (uint256 i = 0; i < tokens.length; i++) {
            address token = tokens[i];
            for (uint256 j = 0; j < i; j++) {
                if (tokens[j] == token) revert AccountingTokenPathInvalid();
            }
            if (token == borrowToken) includesBorrowToken = true;
            uint256 tokenBalance = token == address(0)
                ? address(this).balance
                : IERC20(token).balanceOf(address(this));
            bytes32 tokenSlot = keccak256(abi.encode(ACCOUNTING_TOKEN_SLOT_PREFIX, i));
            bytes32 balanceSlot = keccak256(abi.encode(ACCOUNTING_BALANCE_SLOT_PREFIX, token));
            assembly {
                tstore(tokenSlot, token)
                tstore(balanceSlot, tokenBalance)
            }
        }
        if (!includesBorrowToken) revert AccountingTokenPathInvalid();
        assembly { tstore(countSlot, mload(tokens)) }
    }

    function _assertNoAccountingTokenLoss(address borrowToken, address weth) private {
        bytes32 countSlot = ACCOUNTING_COUNT_SLOT;
        uint256 count;
        assembly { count := tload(countSlot) }
        if (count == 0 || count > MAX_ACCOUNTING_TOKENS) revert AccountingTokenPathInvalid();

        bool ethWethBorrow = borrowToken == address(0) || borrowToken == weth;
        for (uint256 i = 0; i < count; i++) {
            bytes32 tokenSlot = keccak256(abi.encode(ACCOUNTING_TOKEN_SLOT_PREFIX, i));
            address token;
            assembly { token := tload(tokenSlot) }
            if (token == borrowToken || (ethWethBorrow && (token == address(0) || token == weth))) continue;

            bytes32 balanceSlot = keccak256(abi.encode(ACCOUNTING_BALANCE_SLOT_PREFIX, token));
            uint256 baseline;
            assembly { baseline := tload(balanceSlot) }
            uint256 finalBalance = token == address(0)
                ? address(this).balance
                : IERC20(token).balanceOf(address(this));
            if (finalBalance < baseline) revert AccountingTokenLoss(token, baseline, finalBalance);
        }
    }

    function _dispatch(address target, uint256 value, bytes calldata payload) private {
        (bool success, bytes memory reason) = address(this).call(
            abi.encodeWithSelector(IMevBotOmniV2PackedExecutor.execOne.selector, target, value, payload)
        );
        if (!success) assembly { revert(add(reason, 32), mload(reason)) }
    }
}

/// @notice Omni executor V2: same as MevBotOmni + in-tx coinbase bribe inside flash loan callbacks.
/// @dev Differences vs V1:
///      - receiveFlashLoan userData: [minProfit:32][bribePct:1][packedCalls:N]
///      - executeOperation params: abi.encode(targets, payloads, values, minProfit, uint8 bribePct)
///      - Both pay block.coinbase bribe AFTER flash repayment, no separate sweetener tx needed.
contract MevBotOmniV2 is IUniswapV3SwapCallback {
    // ============ BUILD SALT ============
    uint256 private constant _BUILD_NONCE = 0x5230325f56325f4f4d4e49;  // V2 bytecode differentiator

    // ============ ROLES ============
    address public immutable owner;   // should be a multisig
    address public operator;          // hot key: can execute, cannot withdraw/config
    // Multi-wallet: many hot EOAs can execute in parallel (nonce parallelism). The
    // legacy single `operator` above stays valid; this mapping is the new authority.
    mapping(address => bool) public operators;

    // ============ CORE ADDRS ============
    address public immutable WETH;
    address public immutable BALANCER_VAULT;
    address public immutable AAVE_V3_POOL;
    address private immutable _executionModule;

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

    // ============ ADDITIONAL FLASH LOAN PROVIDERS (mainnet) ============
    // MakerDAO DssFlash — mints DAI from thin air, ~0 fee, max ~500M DAI line.
    address public constant DSS_FLASH = 0x60744434d6339a6B27d73d9Eda62b6F66a0a04FA;
    address public constant DAI       = 0x6B175474E89094C44Da98b954EedeAC495271d0F;
    // Morpho Blue — flash loan, 0 fee, multi-token.
    address public constant MORPHO_BLUE = 0xBBBBBbbBBb9cC5e90e3b3Af64bdAF62C37EEFFCb;
    // Spark Lend Pool — Aave V3-compatible callback; use the premium returned at runtime.
    address public constant SPARK_POOL = 0xC13e21B648A5Ee794902342038FF3aDAB66BE987;

    // V2 pair callback verification (CREATE2)
    address public constant UNIV2_FACTORY    = 0x5C69bEe701ef814a2B6a3EDD4B1652CB9cc5aA6f;
    bytes32 public constant UNIV2_INIT_HASH  = 0x96e8ac4277198ff8b6f785478aa9a39f403cb768dd02cbee326c3e7da348845f;
    address public constant SUSHI_FACTORY    = 0xC0AEe478e3658e2610c5F7A4A2E1777cE9e4f2Ac;
    bytes32 public constant SUSHI_INIT_HASH  = 0xe18a34eb0e04b04f7a0ac29a6e80748dca96319b42c54d679cb821dca90c6303;
    // ============ V3 CALLBACK VERIFICATION ============
    address public immutable UNISWAP_V3_FACTORY;
    bytes32 public immutable UNISWAP_V3_POOL_INIT_CODE_HASH;

    // Optional Pancake V3 verification (set to 0x0 to disable Pancake callback support)
    address public immutable PANCAKE_V3_FACTORY;
    bytes32 public immutable PANCAKE_V3_POOL_INIT_CODE_HASH;

    // ============ TRANSIENT STORAGE SLOTS (EIP-1153) ============
    // slot 0: reentrancy guard (1 = locked, 0 = unlocked)
    // slot 1: pending flash loan hash (keccak256 of tokens+amounts)
    // slot 2: pre-flash ETH+WETH balance snapshot (balance trap fix)
    // slot 3: pending V4 unlock hash
    // slot 9: pending Maker/Morpho flash amount
    // All slots reset at end of transaction — no SSTORE needed.

    // ============ SECURITY STATE ============
    bool public paused;

    modifier onlyV4PoolManager() {
        if (msg.sender != UNISWAP_V4_POOL_MANAGER) revert InvalidCallbackCaller();
        _;
    }

    // Sweep-after-each-run: keep contract balance minimal even if operator key is compromised
    bool public sweepAfterRun = true;

    // Approval-spender allowlist; this controls token approvals only.
    mapping(address => bool) public routerAllowed;
    bool public routerAllowlistFrozen;

    // Packed-call targets are a separate trust boundary from token approval spenders.
    // No targets are enabled by default; the owner must explicitly authorize each
    // router, pool, or manager address used by an execution route.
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
    error ProfitFail();
    error PackedCallsInvalid();
    error AccountingTokenPathInvalid();
    error AccountingTokenLoss(address token, uint256 baseline, uint256 finalBalance);

    // ============ EVENTS ============
    event OperatorChanged(address indexed oldOperator, address indexed newOperator);
    event RouterAllowlistChanged(address indexed router, bool allowed);
    event ExecutionTargetAllowlistChanged(address indexed target, bool allowed);
    event ArbitrageFailed(bytes reason);
    /// @notice Profit measured in borrowToken before gas and after flash repayment.
    /// @dev Off-chain PnL accounting subtracts coinbaseBribe and receipt gas cost.
    event ArbitrageExecuted(address indexed borrowToken, uint256 grossProfit, uint256 coinbaseBribe);
    event PausedStateChanged(bool paused);
    event RouterAllowlistFrozen();

    // ============ MODIFIERS ============
    modifier onlyOwner() {
        if (msg.sender != owner) revert Unauthorized();
        _;
    }

    modifier onlyOperatorOrOwner() {
        if (msg.sender != operator && msg.sender != owner && msg.sender != address(this) && !operators[msg.sender]) revert Unauthorized();
        _;
    }

    modifier nonReentrant() {
        // EIP-1153: TSTORE slot 0 as reentrancy guard — ~19k gas cheaper than SSTORE cold write.
        uint256 _rl;
        assembly { _rl := tload(0) }
        if (_rl != 0) revert Reentrancy();
        assembly { tstore(0, 1) }
        _;
        assembly { tstore(0, 0) }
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

    /// @dev Aave V3 + Spark Lend share the same executeOperation callback selector.
    /// We allow either pool address — request function decides which one initiated.
    modifier onlyAaveOrSpark() {
        if (msg.sender != AAVE_V3_POOL && msg.sender != SPARK_POOL) revert InvalidCallbackCaller();
        _;
    }

    modifier onlyMaker() {
        if (msg.sender != DSS_FLASH) revert InvalidCallbackCaller();
        _;
    }

    modifier onlyMorpho() {
        if (msg.sender != MORPHO_BLUE) revert InvalidCallbackCaller();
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
        _executionModule = address(new MevBotOmniV2ExecutionModule());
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
    /// @notice Multi-wallet: authorize/deauthorize a hot EOA (parallel nonce execution).
    function addOperator(address op) external onlyOwner { operators[op] = true; emit OperatorChanged(address(0), op); }
    function removeOperator(address op) external onlyOwner { operators[op] = false; emit OperatorChanged(op, address(0)); }
    /// @notice Batch-authorize several operators in one tx.
    function addOperators(address[] calldata ops) external onlyOwner {
        for (uint256 i = 0; i < ops.length; i++) { operators[ops[i]] = true; }
    }
    function setRouterAllowed(address router, bool allowed) external onlyOwner {
        if (routerAllowlistFrozen) revert AllowlistFrozen();
        routerAllowed[router] = allowed;
        emit RouterAllowlistChanged(router, allowed);
    }

    /// @notice Explicitly authorize or revoke an address used by packed execution calls.
    /// @dev This list is independent of routerAllowed, which only controls token approvals.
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

    /// @notice Permanently freezes the approval-spender allowlist. Irreversible.
    /// @dev This does not restrict packed execution targets; it freezes owner-managed token approvals.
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
        _maxApproved[token][router] = true;
    }

    /// @notice FIX C: Pre-warm the approve cache for (token, spender) pairs.
    /// Call once after deploy to eliminate first-arb cold-write overhead (~25k gas/pair).
    /// Suggested pairs:
    ///   - WETH/USDC/USDT/DAI/WBTC × AAVE_V3_POOL
    ///   - WETH/USDC/USDT/DAI/WBTC × SPARK_POOL
    ///   - WETH/USDC/USDT/DAI/WBTC × MORPHO_BLUE
    ///   - DAI × DSS_FLASH
    /// Tokens × spenders is iterated as a Cartesian product for convenience.
    function prewarmApprovals(address[] calldata tokens, address[] calldata spenders) external onlyOwner {
        for (uint256 i = 0; i < tokens.length; i++) {
            for (uint256 j = 0; j < spenders.length; j++) {
                _ensureMaxApproved(tokens[i], spenders[j]);
            }
        }
    }

    /// @notice FIX C: Inspect current cache state for diagnostic / off-chain monitoring.
    function isApproved(address token, address spender) external view returns (bool) {
        return _maxApproved[token][spender];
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

    // ============ FIX B: APPROVE CACHE ============
    // Saves ~25k gas per repeat arb by skipping approve(0)+approve(max) when already maxed.
    // Storage slot per (token, spender) pair. First-use writes once; subsequent reads are warm.
    mapping(address => mapping(address => bool)) private _maxApproved;

    /// @dev Approve `spender` for `token` to type(uint256).max if not already cached.
    /// Resets to 0 first to support non-standard ERC20s like USDT (defensive).
    function _ensureMaxApproved(address token, address spender) internal {
        if (_maxApproved[token][spender]) return;
        _safeApprove(token, spender, 0);
        _safeApprove(token, spender, type(uint256).max);
        _maxApproved[token][spender] = true;
    }

    // ============ FIX A: PER-TOKEN PROFIT MEASUREMENT ============
    // For non-WETH borrows, profit is measured in the borrowed token's own balance,
    // NOT in ETH+WETH. Without this, a DAI/USDC/USDT flash loan would always show
    // zero profit on _totalEthWeth() and revert SwapFailed.
    function _profitBaseline(address borrowToken) internal view returns (uint256) {
        if (borrowToken == WETH || borrowToken == address(0)) {
            return _totalEthWeth();
        }
        return IERC20(borrowToken).balanceOf(address(this));
    }

    function _delegateExecutionModule(bytes memory moduleCall) private {
        (bool success, bytes memory reason) = _executionModule.delegatecall(moduleCall);
        if (!success) assembly { revert(add(reason, 32), mload(reason)) }
    }

    /// @dev The module executes in this contract's transient-storage and balance context.
    function _snapshotAccountingTokens(address[] memory tokens) internal {
        address borrowToken;
        assembly { borrowToken := tload(6) }
        _delegateExecutionModule(
            abi.encodeWithSelector(
                IMevBotOmniV2ExecutionModule.snapshotAccountingTokens.selector,
                tokens,
                borrowToken
            )
        );
    }

    function _assertNoAccountingTokenLoss(address borrowToken) internal {
        _delegateExecutionModule(
            abi.encodeWithSelector(
                IMevBotOmniV2ExecutionModule.assertNoAccountingTokenLoss.selector,
                borrowToken,
                WETH
            )
        );
    }

    /// @dev Common end-of-callback gate: measure profit in `borrowToken`, deduct
    /// the optional coinbase bribe, and enforce minProfit on the amount retained
    /// after that payment. Non-WETH profits remain in token form; those routes
    /// use the transaction priority fee for their builder bid.
    function _finalizeProfit(
        address borrowToken,
        uint256 preFlashBalance,
        uint256 minProfit,
        uint8 bribePct
    ) internal {
        _assertNoAccountingTokenLoss(borrowToken);
        uint256 endBalance = _profitBaseline(borrowToken);
        if (endBalance <= preFlashBalance) revert SwapFailed();
        uint256 grossProfit = endBalance - preFlashBalance;
        if (bribePct > 100) revert Unauthorized();
        uint256 bribe;
        // In-tx coinbase bribe only when profit denominated in WETH (we can withdraw to ETH).
        if ((borrowToken == WETH || borrowToken == address(0)) && bribePct > 0) {
            bribe = (grossProfit * bribePct) / 100;
        }
        uint256 retainedProfit = grossProfit - bribe;
        if (retainedProfit < minProfit) revert ProfitFail();
        if (bribe > 0) _payBribeSafe(bribe);
        emit ArbitrageExecuted(borrowToken, grossProfit, bribe);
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

    /// @dev V3 swap callbacks may only settle calls initiated inside a guarded executor entrypoint.
    function _requireActiveExecution() internal view {
        uint256 executionLock;
        assembly { executionLock := tload(0) }
        if (executionLock != 1) revert InvalidCallbackCaller();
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
        if (endTotal <= startTotal) revert SwapFailed();
        uint256 profit = endTotal - startTotal;

        if (bribePercentage > 100) revert Unauthorized();
        uint256 bribe = (profit * bribePercentage) / 100;
        uint256 netProfit = profit - bribe;
        if (netProfit < minProfit) revert ProfitFail();

        if (bribe > 0) _payBribeSafe(bribe);
        if (sweepAfterRun) _sweepEthWethToOwner();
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
        uint256 startTotal = _totalEthWeth();

        // EIP-1153: TSTORE slot 3 for V4 unlock hash guard.
        bytes32 _v4h = keccak256(v4CallbackData);
        assembly { tstore(3, _v4h) }
        IPoolManager(UNISWAP_V4_POOL_MANAGER).unlock(v4CallbackData);
        assembly { tstore(3, 0) }

        uint256 endTotal = _totalEthWeth();
        if (endTotal <= startTotal) revert SwapFailed();
        uint256 profit = endTotal - startTotal;

        if (bribePercentage > 100) revert Unauthorized();
        uint256 bribe = (profit * bribePercentage) / 100;
        uint256 netProfit = profit - bribe;
        if (netProfit < minProfit) revert ProfitFail();

        if (bribe > 0) _payBribeSafe(bribe);
        if (sweepAfterRun) _sweepEthWethToOwner();
    }

    /// @notice Execute a V4 free-flash route with route-token balance protection.
    /// @dev The callback data uses the versioned A2 packed format and must list WETH.
    function executeV4FreeFlash(bytes calldata v4CallbackData, uint256 minProfit, uint8 bribePercentage)
        external
        payable
        onlyOperatorOrOwner
        nonReentrant
        whenNotPaused
    {
        if (bribePercentage > 100) revert Unauthorized();
        uint256 startTotal = _totalEthWeth();
        bytes32 callbackHash = keccak256(v4CallbackData);
        address borrowToken = WETH;
        assembly {
            tstore(3, callbackHash)
            tstore(6, borrowToken)
            tstore(7, 4)
        }
        IPoolManager(UNISWAP_V4_POOL_MANAGER).unlock(v4CallbackData);
        assembly {
            tstore(3, 0)
            tstore(6, 0)
            tstore(7, 0)
        }

        _assertNoAccountingTokenLoss(borrowToken);
        uint256 endTotal = _totalEthWeth();
        if (endTotal <= startTotal) revert SwapFailed();
        uint256 grossProfit = endTotal - startTotal;
        uint256 bribe = (grossProfit * bribePercentage) / 100;
        if (grossProfit - bribe < minProfit) revert ProfitFail();
        if (bribe > 0) _payBribeSafe(bribe);
        emit ArbitrageExecuted(borrowToken, grossProfit, bribe);
        if (sweepAfterRun) _sweepEthWethToOwner();
    }

    // ============ V4 JUST-IN-TIME LIQUIDITY ============
    /// @notice Add (liquidityDelta>0) or remove (<0) concentrated V4 liquidity in
    /// [tickLower,tickUpper]. JIT = call with +L just before a large swap (own tx),
    /// then -L right after (own tx). V4 positions are keyed by (owner,ticks,salt) —
    /// NO NFT — so mint and burn use the same coords. modifyLiquidity returns the
    /// exact deltas, so settle/take are exact (no dynamic-amount problem).
    /// On burn the contract collects principal + accrued fees; profit is gated.
    /// Tokens to mint must already be held by this contract (operator pre-funds).
    function jitV4(
        V4PoolKey calldata key,
        int24 tickLower,
        int24 tickUpper,
        int128 liquidityDelta,
        uint256 minProfit,
        uint8 bribePercentage
    ) external payable onlyOperatorOrOwner nonReentrant whenNotPaused {
        if (bribePercentage > 100) revert Unauthorized();
        bool isBurn = liquidityDelta < 0;
        uint256 startTotal = isBurn ? _totalEthWeth() : 0;

        bytes memory data = abi.encode(
            key,
            V4ModifyLiquidityParams({
                tickLower: tickLower,
                tickUpper: tickUpper,
                liquidityDelta: int256(liquidityDelta),
                salt: bytes32(0)
            })
        );
        // tstore slot 7 = 1 marks a JIT unlock (vs packed-call executeV4 unlock).
        bytes32 _h = keccak256(data);
        assembly { tstore(3, _h) tstore(7, 1) }
        IPoolManager(UNISWAP_V4_POOL_MANAGER).unlock(data);
        assembly { tstore(3, 0) tstore(7, 0) }

        if (isBurn) {
            uint256 endTotal = _totalEthWeth();
            if (endTotal <= startTotal) revert SwapFailed();
            uint256 profit = endTotal - startTotal;
            uint256 bribe = (profit * bribePercentage) / 100;
            if (profit - bribe < minProfit) revert ProfitFail();
            if (bribe > 0) _payBribeSafe(bribe);
            if (sweepAfterRun) _sweepEthWethToOwner();
        }
    }

    /// @notice Uniswap-V3 / Pancake-V3 JIT liquidity. liquidityDelta > 0 mints a
    /// concentrated position (pool calls uniswapV3MintCallback / pancakeV3MintCallback to
    /// pull the owed tokens); liquidityDelta < 0 burns + collects (principal + the fees the
    /// victim swap paid our range). Two bundle txs: mint(+L) before the victim, burn(-L)
    /// after. Mirrors jitV4. The deployed competition makes its biggest money here (V3
    /// `virtualLiquidity`), which we previously could not do — only jitV4 existed.
    function jitV3(
        address pool,
        int24 tickLower,
        int24 tickUpper,
        int128 liquidityDelta,
        uint256 minProfit,
        uint8 bribePercentage
    ) external onlyOperatorOrOwner nonReentrant whenNotPaused {
        if (bribePercentage > 100) revert Unauthorized();
        if (liquidityDelta < 0) {
            uint256 startTotal = _totalEthWeth();
            uint128 liq = uint128(uint256(int256(-liquidityDelta)));
            IUniswapV3PoolJIT(pool).burn(tickLower, tickUpper, liq);
            IUniswapV3PoolJIT(pool).collect(address(this), tickLower, tickUpper, type(uint128).max, type(uint128).max);
            uint256 endTotal = _totalEthWeth();
            if (endTotal <= startTotal) revert SwapFailed();
            uint256 profit = endTotal - startTotal;
            uint256 bribe = (profit * bribePercentage) / 100;
            if (profit - bribe < minProfit) revert ProfitFail();
            if (bribe > 0) _payBribeSafe(bribe);
            if (sweepAfterRun) _sweepEthWethToOwner();
        } else {
            uint128 liq = uint128(uint256(int256(liquidityDelta)));
            // tstore slot 8 = the pool we're minting into, so the mint callback can verify
            // it's the legitimate caller (the pool) before paying the owed tokens.
            assembly { tstore(8, pool) }
            IUniswapV3PoolJIT(pool).mint(address(this), tickLower, tickUpper, liq, "");
            assembly { tstore(8, 0) }
        }
    }

    /// @dev Pay the tokens a V3 pool is owed for a JIT mint. Shared by the Uniswap and
    /// Pancake mint-callback names. Caller MUST be the pool we stored in jitV3.
    function _payMintOwed(uint256 amount0Owed, uint256 amount1Owed) internal {
        address expectedPool;
        assembly { expectedPool := tload(8) }
        if (expectedPool == address(0) || msg.sender != expectedPool) revert Unauthorized();
        if (amount0Owed > 0 && !IERC20(IUniswapV3PoolJIT(msg.sender).token0()).transfer(msg.sender, amount0Owed)) {
            revert FlashLoanRepaymentFailed();
        }
        if (amount1Owed > 0 && !IERC20(IUniswapV3PoolJIT(msg.sender).token1()).transfer(msg.sender, amount1Owed)) {
            revert FlashLoanRepaymentFailed();
        }
    }

    function uniswapV3MintCallback(uint256 amount0Owed, uint256 amount1Owed, bytes calldata) external {
        _payMintOwed(amount0Owed, amount1Owed);
    }

    function pancakeV3MintCallback(uint256 amount0Owed, uint256 amount1Owed, bytes calldata) external {
        _payMintOwed(amount0Owed, amount1Owed);
    }

    /// @notice Native delta-aware V4 exact-input swap, callable ONLY as a self-call
    /// from within a packed-call sequence (executeUltra / flash callback). Reads the
    /// exact BalanceDelta from PoolManager.swap and settles input / takes output —
    /// no Universal Router, no Permit2, much cheaper gas for V4 arb hops. Output of
    /// `amountIn` of the input currency lands in this contract for the next hop.
    function swapV4ExactIn(V4PoolKey calldata key, bool zeroForOne, uint128 amountIn, uint256 minAmountOut)
        external
    {
        if (msg.sender != address(this)) revert Unauthorized();
        bytes memory data = abi.encode(key, zeroForOne, amountIn, minAmountOut);
        bytes32 _h = keccak256(data);
        assembly { tstore(3, _h) tstore(7, 3) }
        IPoolManager(UNISWAP_V4_POOL_MANAGER).unlock(data);
        assembly { tstore(3, 0) tstore(7, 0) }
    }

    /// @notice Uniswap V4 PoolManager callback. The immutable module runs in this contract's context.
    function unlockCallback(bytes calldata data) external onlyV4PoolManager returns (bytes memory) {
        bytes memory callData = abi.encodeWithSelector(
            IMevBotOmniV2ExecutionModule.unlockCallback.selector,
            data
        );
        (bool success, bytes memory result) = _executionModule.delegatecall(callData);
        if (!success) assembly { revert(add(result, 32), mload(result)) }
        return abi.decode(result, (bytes));
    }
    /// @dev Memory-based version of packed call executor for flash loan callbacks
    function _executePackedMemInternal(bytes memory d) internal {
        address borrowToken;
        assembly { borrowToken := tload(6) }
        _delegateExecutionModule(
            abi.encodeWithSelector(
                IMevBotOmniV2ExecutionModule.executePackedMemory.selector,
                d,
                borrowToken
            )
        );
    }

        /// @dev Execute packed calls format: [numCalls:1][target:20][value:32][payloadLen:2][payload:N]...
    function _executePackedYul(bytes calldata packedCalls) internal {
        _delegateExecutionModule(
            abi.encodeWithSelector(
                IMevBotOmniV2ExecutionModule.executePackedYul.selector,
                packedCalls
            )
        );
    }


    /// @dev Self-call dispatcher for packed execution; target authorization comes from its guarded parent.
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
        // Profit is measured in one borrowed token. Multi-token loans need an explicit
        // portfolio valuation and loss model before they can be accepted.
        // Slot 1 = expected hash, slot 2 = pre-flash baseline, slot 6 = primary borrow token.
        if (tokens.length != 1 || amounts.length != 1) revert PackedCallsInvalid();
        address borrowToken = tokens[0];
        bytes32 _h = keccak256(abi.encode(tokens, amounts));
        bytes32 userDataHash = keccak256(userData);
        uint256 _preBalance = _profitBaseline(borrowToken);
        assembly {
            tstore(1, _h)
            tstore(2, _preBalance)
            tstore(6, borrowToken)
            tstore(11, userDataHash)
        }
        IBalancerVault(BALANCER_VAULT).flashLoan(address(this), tokens, amounts, userData);
        assembly { tstore(1, 0) tstore(2, 0) tstore(6, 0) tstore(11, 0) }
    }

    function receiveFlashLoan(address[] memory tokens, uint256[] memory amounts, uint256[] memory feeAmounts, bytes memory userData)
        external
        onlyBalancer
    {
        // EIP-1153: verify hash from TSTORE slot 1; load pre-flash balance from slot 2.
        bytes32 _storedHash;
        bytes32 _storedUserDataHash;
        uint256 preFlashBalance;
        address borrowToken;
        assembly {
            _storedHash := tload(1)
            preFlashBalance := tload(2)
            borrowToken := tload(6)
            _storedUserDataHash := tload(11)
        }
        if (tokens.length != 1 || amounts.length != 1 || feeAmounts.length != 1 || tokens[0] != borrowToken) {
            revert PackedCallsInvalid();
        }
        if (_storedHash != keccak256(abi.encode(tokens, amounts))) revert InvalidCallbackCaller();
        if (_storedUserDataHash != keccak256(userData)) revert InvalidCallbackCaller();

        // V2 userData layout: [minProfit:32][bribePct:1][packedCalls:N]
        if (userData.length < 33) revert PackedCallsInvalid();
        uint256 minProfit;
        uint8 bribePct;
        assembly {
            minProfit := mload(add(userData, 32))
            bribePct := byte(0, mload(add(userData, 64)))
        }
        if (bribePct > 100) revert Unauthorized();

        uint256 packedLen = userData.length - 33;
        bytes memory packedCalls = new bytes(packedLen);
        assembly {
            let src := add(userData, 65)
            let dst := add(packedCalls, 32)
            for { let i := 0 } lt(i, packedLen) { i := add(i, 32) } {
                mstore(add(dst, i), mload(add(src, i)))
            }
        }

        _executePackedMemInternal(packedCalls);

        // Repay flash loan FIRST — Balancer checks balance immediately on return.
        for (uint256 i = 0; i < tokens.length; i++) {
            uint256 amountToRepay = amounts[i] + feeAmounts[i];
            if (IERC20(tokens[i]).balanceOf(address(this)) < amountToRepay) revert InsufficientRepayment();
            if (!IERC20(tokens[i]).transfer(BALANCER_VAULT, amountToRepay)) revert FlashLoanRepaymentFailed();
        }

        // FIX A: profit measurement now in the borrowed token (slot 6), not just ETH+WETH.
        _finalizeProfit(borrowToken, preFlashBalance, minProfit, bribePct);
    }

    // ============ AAVE FLASH LOAN ============
    function requestAaveFlashLoan(address[] calldata assets, uint256[] calldata amounts, bytes calldata params)
        external
        onlyOperatorOrOwner
        nonReentrant
        whenNotPaused
    {
        // The profit guard is denominated in one borrowed asset. Multi-asset
        // loans need a portfolio valuation model before they can be accepted.
        if (assets.length != 1 || amounts.length != 1) revert PackedCallsInvalid();
        address borrowToken = assets[0];
        bytes32 _h = keccak256(abi.encode(assets, amounts));
        bytes32 paramsHash = keccak256(params);
        uint256 _preBalance = _profitBaseline(borrowToken);
        assembly { tstore(1, _h) tstore(2, _preBalance) tstore(6, borrowToken) tstore(11, paramsHash) }
        uint256[] memory modes = new uint256[](assets.length);
        IAavePool(AAVE_V3_POOL).flashLoan(address(this), assets, amounts, modes, address(this), params, 0);
        assembly { tstore(1, 0) tstore(2, 0) tstore(6, 0) tstore(11, 0) }
    }

    function executeOperation(
        address[] calldata assets,
        uint256[] calldata amounts,
        uint256[] calldata premiums,
        address initiator,
        bytes calldata params
    ) external onlyAaveOrSpark returns (bool) {
        if (assets.length != 1 || amounts.length != 1 || premiums.length != 1) revert PackedCallsInvalid();
        if (initiator != address(this)) revert Unauthorized();
        bytes32 _storedHash;
        bytes32 _storedParamsHash;
        uint256 preFlashBalance;
        address borrowToken;
        assembly {
            _storedHash := tload(1)
            preFlashBalance := tload(2)
            borrowToken := tload(6)
            _storedParamsHash := tload(11)
        }
        if (_storedHash != keccak256(abi.encode(assets, amounts))) revert InvalidCallbackCaller();
        if (_storedParamsHash != keccak256(params)) revert InvalidCallbackCaller();

        // V2 params also carry the deduplicated route token set used for balance protection.
        (
            address[] memory targets,
            bytes[] memory payloads,
            uint256[] memory values,
            uint256 minProfit,
            uint8 bribePct,
            address[] memory accountingTokens
        ) = abi.decode(params, (address[], bytes[], uint256[], uint256, uint8, address[]));
        if (bribePct > 100) revert Unauthorized();
        if (targets.length != payloads.length || targets.length != values.length) revert PackedCallsInvalid();
        _snapshotAccountingTokens(accountingTokens);

        for (uint256 i = 0; i < targets.length; i++) {
            if (!executionTargetAllowed[targets[i]]) revert TargetNotAllowed();
            (bool success, ) = targets[i].call{value: values[i]}(payloads[i]);
            if (!success) revert SwapFailed();
        }

        // FIX B: cached approve — first arb writes the cache, subsequent reuse the warm slot.
        // Aave/Spark pull (amount + premium) via transferFrom AFTER this returns.
        address poolToRepay = msg.sender;
        for (uint256 i = 0; i < assets.length; i++) {
            uint256 amountToRepay = amounts[i] + premiums[i];
            if (IERC20(assets[i]).balanceOf(address(this)) < amountToRepay) revert InsufficientRepayment();
            _ensureMaxApproved(assets[i], poolToRepay);
        }

        // Aave/Spark pull repayment after this callback returns. Exclude both the
        // borrowed principal and premium from the baseline so minProfit measures
        // the balance that remains after the lender has been repaid.
        uint256 postRepaymentBaseline = preFlashBalance;
        for (uint256 i = 0; i < assets.length; i++) {
            if (assets[i] == borrowToken) {
                postRepaymentBaseline += amounts[i] + premiums[i];
            }
        }
        _finalizeProfit(borrowToken, postRepaymentBaseline, minProfit, bribePct);
        return true;
    }

    // ============ V3 CALLBACKS ============
    function uniswapV3SwapCallback(int256 amount0Delta, int256 amount1Delta, bytes calldata data) external override {
        _requireActiveExecution();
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

    /// @notice Uniswap V3 flash callback (arb-capable).
    /// data layout: abi.encode(token0, token1, fee, amount0, amount1, minProfit, bribePct, packedCalls)
    function uniswapV3FlashCallback(uint256 fee0, uint256 fee1, bytes calldata data) external {
        _requireActiveExecution();
        bytes32 expectedContext;
        assembly { expectedContext := tload(10) }
        if (expectedContext == bytes32(0) || expectedContext != keccak256(abi.encode(msg.sender, keccak256(data)))) {
            revert InvalidCallbackCaller();
        }
        // Consume before any external calls so the request cannot be replayed reentrantly.
        assembly { tstore(10, 0) }

        (
            address token0,
            address token1,
            uint24 fee,
            uint256 amount0,
            uint256 amount1,
            uint256 minProfit,
            uint8 bribePct,
            bytes memory packedCalls
        ) = abi.decode(data, (address, address, uint24, uint256, uint256, uint256, uint8, bytes));
        _verifyUniswapCallback(token0, token1, fee);
        if (bribePct > 100) revert Unauthorized();

        uint256 preFlashBalance;
        address borrowToken;
        assembly {
            preFlashBalance := tload(2)
            borrowToken := tload(6)
        }

        if (packedCalls.length > 0) {
            _executePackedMemInternal(packedCalls);
        }

        // Repay loan (amount + fee) — V3 pool reads balance immediately on callback return.
        if (amount0 > 0) {
            uint256 owed0 = amount0 + fee0;
            if (IERC20(token0).balanceOf(address(this)) < owed0) revert InsufficientRepayment();
            if (!IERC20(token0).transfer(msg.sender, owed0)) revert FlashLoanRepaymentFailed();
        }
        if (amount1 > 0) {
            uint256 owed1 = amount1 + fee1;
            if (IERC20(token1).balanceOf(address(this)) < owed1) revert InsufficientRepayment();
            if (!IERC20(token1).transfer(msg.sender, owed1)) revert FlashLoanRepaymentFailed();
        }

        // FIX A: profit measured in the borrowed token (slot 6 set by requestUniV3Flash).
        _finalizeProfit(borrowToken, preFlashBalance, minProfit, bribePct);
    }

    /// @dev PancakeSwap V3 callback. Disabled unless PANCAKE_V3_FACTORY / INIT_CODE_HASH are set.
    function pancakeV3SwapCallback(int256 amount0Delta, int256 amount1Delta, bytes calldata data) external {
        _requireActiveExecution();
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

    // ============ SPARK LEND FLASH LOAN (Aave V3-compatible callback) ============
    /// @notice Same callback shape as Aave; repayment uses the runtime premium supplied by the pool.
    function requestSparkFlashLoan(address[] calldata assets, uint256[] calldata amounts, bytes calldata params)
        external
        onlyOperatorOrOwner
        nonReentrant
        whenNotPaused
    {
        // Keep the callback's borrow-token profit accounting unambiguous.
        if (assets.length != 1 || amounts.length != 1) revert PackedCallsInvalid();
        address borrowToken = assets[0];
        bytes32 _h = keccak256(abi.encode(assets, amounts));
        bytes32 paramsHash = keccak256(params);
        uint256 _preBalance = _profitBaseline(borrowToken);
        assembly { tstore(1, _h) tstore(2, _preBalance) tstore(6, borrowToken) tstore(11, paramsHash) }
        uint256[] memory modes = new uint256[](assets.length);
        IAavePool(SPARK_POOL).flashLoan(address(this), assets, amounts, modes, address(this), params, 0);
        assembly { tstore(1, 0) tstore(2, 0) tstore(6, 0) tstore(11, 0) }
    }

    // ============ UNISWAP V3 FLASH (per-pool, in-pool liquidity) ============
    /// @notice Borrow from a specific Uniswap V3 pool via pool.flash().
    /// @param pool the V3 pool address (callback msg.sender must equal this AND verify by CREATE2)
    /// @param token0 pool.token0() — also used by callback for verification
    /// @param token1 pool.token1()
    /// @param fee pool fee tier (500 / 3000 / 10000)
    /// @param amount0 borrow amount of token0
    /// @param amount1 borrow amount of token1
    /// @param minProfit minimum net profit in WETH+ETH baseline terms
    /// @param bribePct 0..100 — % of net profit forwarded to block.coinbase
    /// @param packedCalls arb steps to execute inside callback
    function requestUniV3Flash(
        address pool,
        address token0,
        address token1,
        uint24 fee,
        uint256 amount0,
        uint256 amount1,
        uint256 minProfit,
        uint8 bribePct,
        bytes calldata packedCalls
    ) external onlyOperatorOrOwner nonReentrant whenNotPaused {
        if (bribePct > 100) revert Unauthorized();
        if ((amount0 == 0) == (amount1 == 0)) revert PackedCallsInvalid();
        // Verify pool matches CREATE2 from token0/token1/fee — prevents borrowing from a fake pool.
        if (pool != _computeV3PoolAddress(UNISWAP_V3_FACTORY, UNISWAP_V3_POOL_INIT_CODE_HASH, token0, token1, fee))
            revert InvalidCallbackCaller();
        // FIX A: borrow token = whichever side is nonzero. Single-sided borrows only (amount0 OR amount1).
        address borrowToken = amount0 > 0 ? token0 : token1;
        uint256 _preBalance = _profitBaseline(borrowToken);
        bytes memory data = abi.encode(token0, token1, fee, amount0, amount1, minProfit, bribePct, packedCalls);
        bytes32 callbackContext = keccak256(abi.encode(pool, keccak256(data)));
        assembly {
            tstore(2, _preBalance)
            tstore(6, borrowToken)
            tstore(10, callbackContext)
        }
        IUniswapV3PoolFlash(pool).flash(address(this), amount0, amount1, data);
        assembly { tstore(2, 0) tstore(6, 0) tstore(10, 0) }
    }

    // ============ UNISWAP V2 / SUSHI FLASH SWAP ============
    /// @notice Borrow via pair.swap with non-empty data (V2 flash swap).
    /// @param pair the V2 pair address
    /// @param amount0Out token0 output (one of amount0Out/amount1Out is nonzero)
    /// @param amount1Out token1 output
    /// @param isSushi true if pair is from SushiSwap factory; false for UniswapV2.
    /// @param minProfit minimum net profit
    /// @param bribePct 0..100
    /// @param packedCalls arb steps to execute inside callback
    function requestUniV2Flash(
        address pair,
        uint256 amount0Out,
        uint256 amount1Out,
        bool isSushi,
        uint256 minProfit,
        uint8 bribePct,
        bytes calldata packedCalls
    ) external onlyOperatorOrOwner nonReentrant whenNotPaused {
        if (bribePct > 100) revert Unauthorized();
        if ((amount0Out == 0) == (amount1Out == 0)) revert PackedCallsInvalid();
        // Verify pair matches CREATE2 against the chosen factory.
        address t0 = IUniswapV2Pair(pair).token0();
        address t1 = IUniswapV2Pair(pair).token1();
        address expected = _computeV2PairAddress(
            isSushi ? SUSHI_FACTORY : UNIV2_FACTORY,
            isSushi ? SUSHI_INIT_HASH : UNIV2_INIT_HASH,
            t0, t1
        );
        if (pair != expected) revert InvalidCallbackCaller();

        // FIX A: borrow token = whichever side is requested.
        address borrowToken = amount0Out > 0 ? t0 : t1;
        uint256 _preBalance = _profitBaseline(borrowToken);
        // slot 4: pending V2 pair (callback verifies msg.sender == tload(4))
        // slot 6: profit-baseline token
        assembly {
            tstore(2, _preBalance)
            tstore(4, pair)
            tstore(6, borrowToken)
        }
        bytes memory data = abi.encode(t0, t1, amount0Out, amount1Out, isSushi, minProfit, bribePct, packedCalls);
        bytes32 callbackDataHash = keccak256(data);
        assembly { tstore(11, callbackDataHash) }
        IUniswapV2Pair(pair).swap(amount0Out, amount1Out, address(this), data);
        assembly { tstore(2, 0) tstore(4, 0) tstore(6, 0) tstore(11, 0) }
    }

    /// @notice UniswapV2 + SushiSwap flash-swap callback (same selector for both).
    function uniswapV2Call(address /*sender*/, uint256 /*amount0*/, uint256 /*amount1*/, bytes calldata data) external {
        // Caller must be the pair we triggered (set in TSTORE slot 4).
        address expectedPair;
        bytes32 expectedDataHash;
        assembly { expectedPair := tload(4) expectedDataHash := tload(11) }
        if (msg.sender != expectedPair) revert InvalidCallbackCaller();
        if (expectedDataHash != keccak256(data)) revert InvalidCallbackCaller();

        (
            address t0,
            address t1,
            uint256 amount0Out,
            uint256 amount1Out,
            bool isSushi,
            uint256 minProfit,
            uint8 bribePct,
            bytes memory packedCalls
        ) = abi.decode(data, (address, address, uint256, uint256, bool, uint256, uint8, bytes));
        // We re-verify the pair against expected CREATE2 (defence-in-depth — TSTORE could be set by caller bug).
        address verified = _computeV2PairAddress(
            isSushi ? SUSHI_FACTORY : UNIV2_FACTORY,
            isSushi ? SUSHI_INIT_HASH : UNIV2_INIT_HASH,
            t0, t1
        );
        if (verified != msg.sender) revert InvalidCallbackCaller();
        if (bribePct > 100) revert Unauthorized();

        uint256 preFlashBalance;
        address borrowToken;
        assembly {
            preFlashBalance := tload(2)
            borrowToken := tload(6)
        }

        if (packedCalls.length > 0) {
            _executePackedMemInternal(packedCalls);
        }

        // Repayment for V2 flash swap: same token, +30bps (1000/997).
        if (amount0Out > 0) {
            uint256 owed = (amount0Out * 1000) / 997 + 1;
            if (IERC20(t0).balanceOf(address(this)) < owed) revert InsufficientRepayment();
            if (!IERC20(t0).transfer(msg.sender, owed)) revert FlashLoanRepaymentFailed();
        }
        if (amount1Out > 0) {
            uint256 owed1 = (amount1Out * 1000) / 997 + 1;
            if (IERC20(t1).balanceOf(address(this)) < owed1) revert InsufficientRepayment();
            if (!IERC20(t1).transfer(msg.sender, owed1)) revert FlashLoanRepaymentFailed();
        }

        // FIX A: profit measured in the borrowed token (slot 6 set by requestUniV2Flash).
        _finalizeProfit(borrowToken, preFlashBalance, minProfit, bribePct);
    }

    // ============ MAKERDAO DSS FLASH (DAI only) ============
    /// @notice Borrow DAI from MakerDAO DssFlash. ERC-3156 callback used.
    function requestMakerFlash(uint256 amount, uint256 minProfit, uint8 bribePct, bytes calldata packedCalls)
        external
        onlyOperatorOrOwner
        nonReentrant
        whenNotPaused
    {
        if (amount == 0) revert PackedCallsInvalid();
        if (bribePct > 100) revert Unauthorized();
        uint256 _preBalance = _profitBaseline(DAI);
        address dai_ = DAI;
        bytes memory data = abi.encode(minProfit, bribePct, packedCalls);
        bytes32 callbackDataHash = keccak256(data);
        assembly { tstore(2, _preBalance) tstore(6, dai_) tstore(9, amount) tstore(11, callbackDataHash) }
        // DssFlash supplies the fee in onFlashLoan; the callback checks and approves amount + fee.
        IDssFlash(DSS_FLASH).flashLoan(address(this), DAI, amount, data);
        assembly { tstore(2, 0) tstore(6, 0) tstore(9, 0) tstore(11, 0) }
    }

    /// @notice ERC-3156 callback (used by MakerDAO DssFlash). After return, DssFlash transferFrom's repayment.
    function onFlashLoan(address initiator, address token, uint256 amount, uint256 fee, bytes calldata data)
        external
        onlyMaker
        returns (bytes32)
    {
        if (initiator != address(this)) revert Unauthorized();
        if (token != DAI) revert InvalidCallbackCaller();
        bytes32 expectedDataHash;
        assembly { expectedDataHash := tload(11) }
        if (expectedDataHash != keccak256(data)) revert InvalidCallbackCaller();
        uint256 expectedAmount;
        assembly { expectedAmount := tload(9) }
        if (expectedAmount == 0 || amount != expectedAmount) revert InvalidCallbackCaller();

        (uint256 minProfit, uint8 bribePct, bytes memory packedCalls) =
            abi.decode(data, (uint256, uint8, bytes));
        if (bribePct > 100) revert Unauthorized();

        uint256 preFlashBalance;
        assembly { preFlashBalance := tload(2) }

        if (packedCalls.length > 0) {
            _executePackedMemInternal(packedCalls);
        }

        // FIX B: cached approve — DssFlash transferFrom's after return.
        uint256 owed = amount + fee;
        if (IERC20(token).balanceOf(address(this)) < owed) revert InsufficientRepayment();
        _ensureMaxApproved(token, DSS_FLASH);

        // DssFlash pulls repayment after this callback returns. Measure profit
        // after principal and fee have been removed from the contract balance.
        _finalizeProfit(DAI, preFlashBalance + owed, minProfit, bribePct);

        return keccak256("ERC3156FlashBorrower.onFlashLoan");
    }

    // ============ MORPHO BLUE FLASH (single asset) ============
    /// @notice Borrow `assets` of `token` from Morpho Blue. Repayment via approve, Morpho transferFrom's after callback.
    function requestMorphoFlash(address token, uint256 assets, uint256 minProfit, uint8 bribePct, bytes calldata packedCalls)
        external
        onlyOperatorOrOwner
        nonReentrant
        whenNotPaused
    {
        if (assets == 0) revert PackedCallsInvalid();
        if (bribePct > 100) revert Unauthorized();
        uint256 _preBalance = _profitBaseline(token);
        // slot 5: pending Morpho borrow token (callback verifies)
        // slot 6: profit-baseline token (shared across providers)
        assembly {
            tstore(2, _preBalance)
            tstore(5, token)
            tstore(6, token)
            tstore(9, assets)
        }
        bytes memory data = abi.encode(token, minProfit, bribePct, packedCalls);
        bytes32 callbackDataHash = keccak256(data);
        assembly { tstore(11, callbackDataHash) }
        IMorpho(MORPHO_BLUE).flashLoan(token, assets, data);
        assembly { tstore(2, 0) tstore(5, 0) tstore(6, 0) tstore(9, 0) tstore(11, 0) }
    }

    /// @notice Morpho Blue flash loan callback; validate the requested asset amount before executing.
    function onMorphoFlashLoan(uint256 assets, bytes calldata data) external onlyMorpho {
        bytes32 expectedDataHash;
        assembly { expectedDataHash := tload(11) }
        if (expectedDataHash != keccak256(data)) revert InvalidCallbackCaller();
        (address token, uint256 minProfit, uint8 bribePct, bytes memory packedCalls) =
            abi.decode(data, (address, uint256, uint8, bytes));
        // Verify token matches what we set in TSTORE
        address expectedToken;
        uint256 expectedAssets;
        assembly {
            expectedToken := tload(5)
            expectedAssets := tload(9)
        }
        if (token != expectedToken) revert InvalidCallbackCaller();
        if (expectedAssets == 0 || assets != expectedAssets) revert InvalidCallbackCaller();
        if (bribePct > 100) revert Unauthorized();

        uint256 preFlashBalance;
        assembly { preFlashBalance := tload(2) }

        if (packedCalls.length > 0) {
            _executePackedMemInternal(packedCalls);
        }

        // Cached approval; Morpho pulls the callback amount via transferFrom after return.
        if (IERC20(token).balanceOf(address(this)) < assets) revert InsufficientRepayment();
        _ensureMaxApproved(token, MORPHO_BLUE);

        // Morpho pulls principal after this callback returns. Exclude it from the
        // profit baseline so the guard checks the post-repayment residual.
        _finalizeProfit(token, preFlashBalance + assets, minProfit, bribePct);
    }

    // ============ V2 PAIR CREATE2 HELPER ============
    function _computeV2PairAddress(address factory, bytes32 initCodeHash, address tokenA, address tokenB)
        internal
        pure
        returns (address pair)
    {
        (address token0, address token1) = tokenA < tokenB ? (tokenA, tokenB) : (tokenB, tokenA);
        pair = address(uint160(uint256(keccak256(abi.encodePacked(
            hex"ff",
            factory,
            keccak256(abi.encodePacked(token0, token1)),
            initCodeHash
        )))));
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

    /// @notice Owner-only arbitrary call — the permanent future-proofing hatch. Lets the
    /// owner interact with ANY protocol the contract wasn't pre-wired for: rescue a stuck
    /// JIT position (burn/collect manually if a bundle half-lands), integrate a future DEX,
    /// claim rewards, migrate, etc. — all WITHOUT a redeploy (deploys are expensive). Not
    /// usable by operators/bots; owner (ideally a multisig) only.
    function ownerExec(address target, uint256 value, bytes calldata payload)
        external
        onlyOwner
        nonReentrant
        returns (bytes memory)
    {
        (bool ok, bytes memory ret) = target.call{value: value}(payload);
        if (!ok) {
            assembly { revert(add(ret, 0x20), mload(ret)) }
        }
        return ret;
    }

    receive() external payable {}
}





