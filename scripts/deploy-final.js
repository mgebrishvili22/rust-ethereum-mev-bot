const hre = require("hardhat");
const fs = require("fs");

async function main() {
  const WETH = "0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2";
  const BALANCER_VAULT = "0xBA12222222228d8Ba445958a75a0704d566BF2C8";
  const AAVE_V3_POOL = "0x87870Bca3F3fD6335C3F4ce8392D69350B4fA4E2";

  console.log("Deploying MevBotUltraFinal to", hre.network.name);
  const [deployer] = await hre.ethers.getSigners();
  const balance = await hre.ethers.provider.getBalance(deployer.address);
  console.log("Deployer:", deployer.address);
  console.log("Balance:", hre.ethers.formatEther(balance), "ETH");

  const Factory = await hre.ethers.getContractFactory("MevBotUltraFinal");
  const gasEst = await deployer.estimateGas(await Factory.getDeployTransaction(WETH, BALANCER_VAULT, AAVE_V3_POOL));
  const feeData = await hre.ethers.provider.getFeeData();
  const totalCost = gasEst * feeData.gasPrice;
  console.log("Estimated gas:", gasEst.toString());
  console.log("Gas price:", hre.ethers.formatUnits(feeData.gasPrice, "gwei"), "gwei");
  console.log("Estimated cost:", hre.ethers.formatEther(totalCost), "ETH");

  if (balance < totalCost) {
    console.error("INSUFFICIENT BALANCE! Need", hre.ethers.formatEther(totalCost), "ETH");
    process.exit(1);
  }

  console.log("\nDeploying...");
  const bot = await Factory.deploy(WETH, BALANCER_VAULT, AAVE_V3_POOL);
  await bot.waitForDeployment();
  const addr = await bot.getAddress();
  console.log("\n=== MevBotUltraFinal DEPLOYED ===");
  console.log("Contract:", addr);
  console.log("TX:", bot.deploymentTransaction().hash);

  // Approve WETH for all routers  
  console.log("\nApproving WETH for all routers...");
  const tx = await bot.approveForAllRouters(WETH);
  await tx.wait();
  console.log("WETH approved for all 7 DEX routers");

  // Save deployment info
  const info = {
    contract: "MevBotUltraFinal",
    address: addr,
    deployer: deployer.address,
    network: hre.network.name,
    txHash: bot.deploymentTransaction().hash,
    timestamp: new Date().toISOString(),
    constructorArgs: [WETH, BALANCER_VAULT, AAVE_V3_POOL]
  };
  fs.writeFileSync("deployment-final.json", JSON.stringify(info, null, 2));
  console.log("\nDeployment info saved to deployment-final.json");

  // Verify on Etherscan
  console.log("\nVerifying on Etherscan...");
  try {
    await hre.run("verify:verify", {
      address: addr,
      constructorArguments: [WETH, BALANCER_VAULT, AAVE_V3_POOL],
    });
    console.log("Verified on Etherscan!");
  } catch (e) {
    console.log("Etherscan verification:", e.message);
  }

  console.log("\n=== DEPLOYMENT COMPLETE ===");
  console.log("Update .env: CONTRACT_ADDRESS=" + addr);
}

main().catch((error) => { console.error(error); process.exitCode = 1; });