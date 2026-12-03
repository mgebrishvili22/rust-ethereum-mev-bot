// SPDX-License-Identifier: MIT
pragma solidity ^0.8.20;

import "forge-std/Script.sol";
import "../contracts/MevBotOmni.sol";

contract DeployNew is Script {
    function run() external {
        uint256 deployerKey = vm.envUint("DEPLOYER_PRIVATE_KEY");
        address wallet = vm.envAddress("DEPLOYER_ADDRESS");
        vm.startBroadcast(deployerKey);
        MevBotOmni bot = new MevBotOmni(
            wallet,  // owner
            wallet,  // operator
            0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2,  // WETH
            0xBA12222222228d8Ba445958a75a0704d566BF2C8,  // Balancer Vault
            0x87870Bca3F3fD6335C3F4ce8392D69350B4fA4E2,  // Aave V3
            0x1F98431c8aD98523631AE4a59f267346ea31F984,  // Uniswap V3 Factory
            0xe34f199b19b2b4f47f68442619d555527d244f78a3297ea89325f843f87b8b54, // UniV3 init code hash
            0x0BFbCF9fa4f9C56B0F40a671Ad40E0805A091865,  // PancakeSwap V3 Factory
            0x6ce8eb472fa82df5469c6ab6d485f17c3ad01ec6338f5e4232627228a0bced3f  // PancakeV3 init code hash
        );
        vm.stopBroadcast();

        console.log("Deployed MevBotOmni at:", address(bot));
    }
}
