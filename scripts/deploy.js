const hre = require("hardhat");

async function main() {
  // Mainnet addresses
  const WETH = "0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2";
  const BALANCER_VAULT = "0xBA12222222228d8Ba445958a75a0704d566BF2C8";
  const AAVE_V3_POOL = "0x87870Bca3F3fD6335C3F4ce8392D69350B4fA4E2";

  console.log("Deploying MevBotPro...");
  console.log("WETH:", WETH);
  console.log("Balancer Vault:", BALANCER_VAULT);
  console.log("Aave V3 Pool:", AAVE_V3_POOL);

  const MevBotPro = await hre.ethers.getContractFactory("MevBotPro");
  const mevBot = await MevBotPro.deploy(WETH, BALANCER_VAULT, AAVE_V3_POOL);

  await mevBot.waitForDeployment();

  const address = await mevBot.getAddress();
  console.log("MevBotPro deployed to:", address);
  console.log("Owner:", await mevBot.owner());

  // Save deployment info
  const fs = require("fs");
  const deploymentInfo = {
    network: hre.network.name,
    address: address,
    weth: WETH,
    balancerVault: BALANCER_VAULT,
    aaveV3Pool: AAVE_V3_POOL,
    deployedAt: new Date().toISOString()
  };
  
  fs.writeFileSync(
    "deployment-" + hre.network.name + ".json",
    JSON.stringify(deploymentInfo, null, 2)
  );
  
  console.log("Deployment info saved!");
  
  // Verify on Etherscan (if not local)
  if (hre.network.name !== "hardhat" && hre.network.name !== "localhost") {
    console.log("Waiting for block confirmations...");
    await new Promise(r => setTimeout(r, 30000)); // Wait 30 seconds
    
    console.log("Verifying on Etherscan...");
    try {
      await hre.run("verify:verify", {
        address: address,
        constructorArguments: [WETH, BALANCER_VAULT, AAVE_V3_POOL],
      });
      console.log("Contract verified!");
    } catch (e) {
      console.log("Verification failed:", e.message);
    }
  }
}

main()
  .then(() => process.exit(0))
  .catch((error) => {
    console.error(error);
    process.exit(1);
  });
