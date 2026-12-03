const hre = require("hardhat");

async function main() {
  // Mainnet addresses
  const WETH = "0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2";
  const BALANCER_VAULT = "0xBA12222222228d8Ba445958a75a0704d566BF2C8";
  const AAVE_V3_POOL = "0x87870Bca3F3fD6335C3F4ce8392D69350B4fA4E2";

  console.log(" Deploying MevBotUltra (Safety V2)...");
  console.log("Network:", hre.network.name);
  console.log("WETH:", WETH);
  console.log("Balancer Vault:", BALANCER_VAULT);
  console.log("Aave V3 Pool:", AAVE_V3_POOL);

  const MevBotUltra = await hre.ethers.getContractFactory("MevBotUltra");
  const mevBot = await MevBotUltra.deploy(WETH, BALANCER_VAULT, AAVE_V3_POOL);

  console.log(" Waiting for deployment confirmation...");
  await mevBot.waitForDeployment();

  const address = await mevBot.getAddress();
  console.log(" MevBotUltra deployed to:", address);
  console.log(" Owner:", await mevBot.owner());

  // Save deployment info
  const fs = require("fs");
  const deploymentInfo = {
    network: hre.network.name,
    contractName: "MevBotUltra",
    address: address,
    weth: WETH,
    balancerVault: BALANCER_VAULT,
    aaveV3Pool: AAVE_V3_POOL,
    deployedAt: new Date().toISOString(),
    deployer: (await hre.ethers.getSigners())[0].address
  };
  
  const filename = `deployment-ultra-${hre.network.name}.json`;
  fs.writeFileSync(filename, JSON.stringify(deploymentInfo, null, 2));
  console.log(` Deployment info saved to ${filename}`);

  console.log("\n Add this to your .env file:");
  console.log(`CONTRACT_ADDRESS=${address}`);
  
  // Verify on Etherscan (if not local)
  if (hre.network.name !== "hardhat" && hre.network.name !== "localhost") {
    console.log("\n Waiting 30 seconds for Etherscan indexing...");
    await new Promise(r => setTimeout(r, 30000));
    
    console.log(" Verifying contract on Etherscan...");
    try {
      await hre.run("verify:verify", {
        address: address,
        constructorArguments: [WETH, BALANCER_VAULT, AAVE_V3_POOL],
      });
      console.log(" Contract verified!");
    } catch (error) {
      console.error(" Verification failed:", error.message);
      console.log("Run this manually:");
      console.log(`npx hardhat verify --network ${hre.network.name} ${address} ${WETH} ${BALANCER_VAULT} ${AAVE_V3_POOL}`);
    }
  }
}

main()
  .then(() => process.exit(0))
  .catch((error) => {
    console.error(error);
    process.exit(1);
  });
