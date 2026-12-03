// SPDX-License-Identifier: MIT
pragma solidity ^0.8.20;

import "forge-std/Script.sol";
import "../contracts/MevBotOmni.sol";

contract DeployOmni is Script {
    function run() external {
        uint256 deployerPk = vm.envUint("DEPLOYER_PRIVATE_KEY");

        // SECURITY: owner MUST be separate cold/multisig wallet
        address owner = vm.envAddress("OWNER_ADDRESS");
        address operator = vm.envAddress("EXECUTOR_ADDRESS");

        require(owner != address(0), "OWNER_ADDRESS is zero");
        require(operator != address(0), "EXECUTOR_ADDRESS is zero");
        address weth = 0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2;
        address balancerVault = 0xBA12222222228d8Ba445958a75a0704d566BF2C8;
        address aavePool = 0x87870Bca3F3fD6335C3F4ce8392D69350B4fA4E2;

        address uniFactory = 0x1F98431c8aD98523631AE4a59f267346ea31F984;
        bytes32 uniInitHash = 0xe34f199b19b2b4f47f68442619d555527d244f78a3297ea89325f843f87b8b54;

        address pancakeFactory = 0x0BFbCF9fa4f9C56B0F40a671Ad40E0805A091865;
        bytes32 pancakeInitHash = 0x6ce8eb472fa82df5469c6ab6d485f17c3ad13c8cd7af59b3d4a8026c5ce0f7e2;

        vm.startBroadcast(deployerPk);

        MevBotOmni bot = new MevBotOmni(
            owner,
            operator,
            weth,
            balancerVault,
            aavePool,
            uniFactory,
            uniInitHash,
            pancakeFactory,
            pancakeInitHash
        );

        vm.stopBroadcast();

        console.log("MevBotOmni deployed:", address(bot));
        console.log("Owner:", bot.owner());
        console.log("Operator:", bot.operator());
    }
}
