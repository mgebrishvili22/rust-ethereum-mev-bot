# 🚀 Deploy MevBot via Remix (5 Minutes)

## Step 1: Open Contract in VS Code ✅

File is already open: `contracts/MevBot.sol`

---

## Step 2: Copy Contract to Remix

1. **Select All Contract Code:**
   ```powershell
   Get-Content "contracts\MevBot.sol" | Set-Clipboard
   ```
   
2. **In Remix (already open):**
   - Left sidebar → "File Explorer"
   - Right-click on "contracts" folder
   - Click "New File"
   - Name: `MevBot.sol`
   - Paste code (Ctrl+V)

---

## Step 3: Compile

1. Left sidebar → "Solidity Compiler" (3rd icon)
2. Select compiler: **0.8.20**
3. Click **"Compile MevBot.sol"**
4. Wait for green checkmark ✅

---

## Step 4: Deploy to Sepolia

### Get Sepolia ETH (Testnet Faucet)
```
https://www.alchemy.com/faucets/ethereum-sepolia
https://sepoliafaucet.com/
```

### Deploy Steps:
1. Left sidebar → "Deploy & Run" (4th icon)
2. Environment: **"Injected Provider - MetaMask"**
3. Network in MetaMask: **Sepolia Test Network**
4. Constructor Parameters:
   ```
   _weth: 0xfFf9976782d46CC05630D1f6eBAb18b2324d6B14
   _balancerVault: 0xBA12222222228d8Ba445958a75a0704d566BF2C8
   ```
5. Click **"Deploy"**
6. Confirm in MetaMask
7. Wait for confirmation
8. **Copy deployed address** (e.g., `0x1234...abcd`)

---

## Step 5: Update Bot Configuration

```powershell
# Edit .env file
notepad .env

# Find this line and update:
CONTRACT_ADDRESS=0xYourDeployedAddressHere
```

**Example:**
```env
CONTRACT_ADDRESS=0x742d35Cc6634C0532925a3b844Bc9e7595f0bEb
```

---

## Step 6: Verify Deployment (Optional)

1. Go to Sepolia Etherscan:
   ```
   https://sepolia.etherscan.io/address/YOUR_CONTRACT_ADDRESS
   ```

2. Click "Contract" tab
3. Click "Verify and Publish"
4. Or use Foundry later:
   ```powershell
   forge verify-contract YOUR_ADDRESS contracts/MevBot.sol:MevBot --chain sepolia
   ```

---

## Step 7: Run Bot! Ξ

```powershell
# Make sure DRY_RUN=true for testing
cargo run --release
```

**Expected Output:**
```
🏁 MEV Bot Starting...
📡 Connected to Sepolia
💼 Contract: 0x742d...
📊 Scanning for opportunities...
```

---

## 🎯 Constructor Addresses (Reference)

### Sepolia Testnet
```solidity
WETH: 0xfFf9976782d46CC05630D1f6eBAb18b2324d6B14
Balancer Vault: 0xBA12222222228d8Ba445958a75a0704d566BF2C8
```

### Mainnet (for production)
```solidity
WETH: 0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2
Balancer Vault: 0xBA12222222228d8Ba445958a75a0704d566BF2C8
```

---

## ✅ Checklist

- [ ] Contract copied to Remix
- [ ] Compiled successfully (0.8.20)
- [ ] MetaMask connected to Sepolia
- [ ] Got testnet ETH from faucet
- [ ] Deployed with correct constructor params
- [ ] Copied contract address
- [ ] Updated `.env` with CONTRACT_ADDRESS
- [ ] Bot running with `cargo run --release`

---

## 🐛 Troubleshooting

**Issue:** "MetaMask is not installed"
- Install: https://metamask.io/download/

**Issue:** "Insufficient funds"
- Get testnet ETH from faucet (links above)

**Issue:** "Contract deployment failed"
- Check constructor parameters
- Make sure you're on Sepolia network
- Try increasing gas limit

**Issue:** Bot can't find contract
- Double-check CONTRACT_ADDRESS in `.env`
- Make sure address starts with 0x
- Restart bot after updating .env

---

## 🎉 Success!

როცა Bot გაეშვა და contract დაიდეპლოა:

```
✅ Smart Contract: Deployed on Sepolia
✅ Bot: Running in DRY_RUN mode
✅ Ready for testing strategies
```

**Next:** Test with small amounts, then → Mainnet! 🚀
