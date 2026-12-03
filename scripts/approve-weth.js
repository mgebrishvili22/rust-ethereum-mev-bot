const hre = require("hardhat");
async function main() {
  const WETH = "0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2";
  const CONTRACT = process.env.CONTRACT_ADDRESS;
  if (!CONTRACT) throw new Error("Set CONTRACT_ADDRESS in the local environment.");
  const bot = await hre.ethers.getContractAt("MevBotUltraFinal", CONTRACT);
  console.log("Calling approveForAllRouters(WETH)...");
  const tx = await bot.approveForAllRouters(WETH);
  console.log("TX sent:", tx.hash);
  const receipt = await tx.wait();
  console.log("Confirmed in block:", receipt.blockNumber);
  console.log("Gas used:", receipt.gasUsed.toString());
  console.log("WETH approved for all 7 DEX routers!");
}
main().catch((error) => { console.error(error); process.exitCode = 1; });