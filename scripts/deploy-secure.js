const hre = require("hardhat");

async function main() {
  const WETH = "0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2";
  const BALANCER_VAULT = "0xBA12222222228d8Ba445958a75a0704d566BF2C8";
  const AAVE_V3_POOL = "0x87870Bca3F3fD6335C3F4ce8392D69350B4fA4E2";

  console.log("Deploying MevBotUltraSecure...");
  console.log("Network:", hre.network.name);

  const MevBot = await hre.ethers.getContractFactory("MevBotUltraSecure");
  const mevBot = await MevBot.deploy(WETH, BALANCER_VAULT, AAVE_V3_POOL);

  console.log("Waiting for deployment...");
  await mevBot.waitForDeployment();

  const address = await mevBot.getAddress();
  console.log("MevBotUltraSecure deployed to:", address);
  console.log("Owner:", await mevBot.owner());

  const fs = require("fs");
  const deploymentInfo = {
    network: hre.network.name,
    contractName: "MevBotUltraSecure",
    address: address,
    weth: WETH,
    balancerVault: BALANCER_VAULT,
    aaveV3Pool: AAVE_V3_POOL,
    deployedAt: new Date().toISOString(),
    deployer: (await hre.ethers.getSigners())[0].address
  };
  
  fs.writeFileSync(`deployment-secure-${hre.network.name}.json`, JSON.stringify(deploymentInfo, null, 2));
  console.log("CONTRACT_ADDRESS=" + address);

  if (hre.network.name !== "hardhat" && hre.network.name !== "localhost") {
    console.log("Waiting for Etherscan...");
    await new Promise(r => setTimeout(r, 30000));
    try {
      await hre.run("verify:verify", {
        address: address,
        constructorArguments: [WETH, BALANCER_VAULT, AAVE_V3_POOL],
      });
    } catch (e) { console.error("Verify failed:", e.message); }
  }
}

main().then(() => process.exit(0)).catch(e => { console.error(e); process.exit(1); });
