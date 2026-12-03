# MevBot Deployment Guide 🚀

## Prerequisites

### 1. Install Foundry
```powershell
# Download and install Foundry
irm get.scoop.sh -outfile 'install.ps1'
.\install.ps1 -RunAsAdmin
scoop install foundry
foundryup
```

### 2. Initialize Foundry Project
```powershell
# Install forge-std library
forge install foundry-rs/forge-std --no-commit
```

### 3. Setup Environment Variables
Create a `.env.deploy` file:
```env
# Deployment wallet (DIFFERENT from bot wallet for security)
PRIVATE_KEY=0xYourDeploymentPrivateKey

# Network RPC
MAINNET_RPC_URL=https://eth-mainnet.g.alchemy.com/v2/YOUR_KEY
SEPOLIA_RPC_URL=https://eth-sepolia.g.alchemy.com/v2/YOUR_KEY

# Contract addresses
WETH_ADDRESS=0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2
BALANCER_VAULT=0xBA12222222228d8Ba445958a75a0704d566BF2C8

# Etherscan for verification
ETHERSCAN_API_KEY=YourEtherscanApiKey
```

## Deployment Steps

### Option 1: Testnet Deployment (Sepolia - RECOMMENDED FIRST)

```powershell
# Load environment
$env:ENV_FILE = ".env.deploy"

# Compile contracts
forge build

# Deploy to Sepolia
forge script script/Deploy.s.sol:DeployMevBot \
    --rpc-url sepolia \
    --broadcast \
    --verify \
    -vvvv

# Check deployment.json for contract address
cat deployment.json
```

### Option 2: Mainnet Deployment (⚠️ REAL MONEY)

```powershell
# Dry run first (simulation)
forge script script/Deploy.s.sol:DeployMevBot \
    --rpc-url mainnet \
    -vvvv

# If simulation succeeds, deploy for real
forge script script/Deploy.s.sol:DeployMevBot \
    --rpc-url mainnet \
    --broadcast \
    --verify \
    -vvvv
```

### Option 3: Local Testing (Anvil)

```powershell
# Start local node (in separate terminal)
anvil

# Deploy to local node
forge script script/Deploy.s.sol:DeployMevBot \
    --rpc-url local \
    --broadcast
```

## Post-Deployment

### 1. Update Bot Config
Copy the deployed contract address to `.env`:
```env
CONTRACT_ADDRESS=0xYourDeployedContractAddress
```

### 2. Verify Deployment
```powershell
# Check contract on Etherscan
# https://etherscan.io/address/0xYourDeployedContractAddress

# Or check via cast
cast code 0xYourDeployedContractAddress --rpc-url mainnet
```

### 3. Fund the Contract
The deployment script automatically funds with 0.1 ETH, but you may need more:
```powershell
# Send ETH to contract for gas
cast send 0xYourDeployedContractAddress \
    --value 1ether \
    --private-key $PRIVATE_KEY \
    --rpc-url mainnet
```

## Security Checklist

- [ ] Deployed from a **dedicated deployment wallet** (not the bot wallet)
- [ ] Contract address added to `.env`
- [ ] Bot wallet address has `onlyOwner` permissions
- [ ] Contract verified on Etherscan
- [ ] Initial test transaction executed successfully
- [ ] Withdrawal functions tested on testnet

## Troubleshooting

### "Insufficient funds for gas"
```powershell
# Check deployer balance
cast balance $DEPLOYER_ADDRESS --rpc-url mainnet

# Fund deployer wallet
```

### "Contract verification failed"
```powershell
# Manually verify on Etherscan
forge verify-contract 0xYourContractAddress \
    MevBot \
    --constructor-args $(cast abi-encode "constructor(address,address)" $WETH $BALANCER_VAULT) \
    --etherscan-api-key $ETHERSCAN_API_KEY
```

### "Nonce too low"
```powershell
# Reset nonce
cast nonce $DEPLOYER_ADDRESS --rpc-url mainnet
```

## Deployment Costs (Estimate)

| Network | Gas Limit | Gas Price | Total Cost |
|---------|-----------|-----------|------------|
| Sepolia | ~2M gas   | 1 gwei    | ~$0.005    |
| Mainnet | ~2M gas   | 30 gwei   | ~$100      |

## Next Steps

After successful deployment:
1. ✅ Run integration tests
2. ✅ Test with dry-run mode
3. ✅ Execute first small arbitrage
4. ✅ Monitor and scale up
