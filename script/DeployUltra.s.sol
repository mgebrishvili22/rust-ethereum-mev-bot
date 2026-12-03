// SPDX-License-Identifier: MIT
pragma solidity ^0.8.20;

import "forge-std/Script.sol";
import "../contracts/MevBotUltra.sol";

/// @title Deploy Script for MevBotUltra
/// @notice Production deployment with proper configuration
contract DeployMevBotUltra is Script {
    function run() external {
        // Load environment variables
        uint256 deployerPrivateKey = vm.envUint("PRIVATE_KEY");
        
        // Mainnet addresses
        address weth = 0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2;
        address balancerVault = 0xBA12222222228d8Ba445958a75a0704d566BF2C8;
        address aavePool = 0x87870Bca3F3fD6335C3F4ce8392D69350B4fA4E2; // AAVE V3 Pool
        
        console.log("====================================");
        console.log("Deploying MevBotUltra...");
        console.log("Deployer:", vm.addr(deployerPrivateKey));
        console.log("====================================");
        
        // Start broadcasting transactions
        vm.startBroadcast(deployerPrivateKey);
        
        // Deploy MevBotUltra contract
        MevBotUltra mevBot = new MevBotUltra(weth, balancerVault, aavePool);
        
        console.log("");
        console.log("====================================");
        console.log("DEPLOYMENT SUCCESSFUL!");
        console.log("====================================");
        console.log("Contract Address:", address(mevBot));
        console.log("Owner:", mevBot.owner());
        console.log("WETH:", weth);
        console.log("Balancer Vault:", balancerVault);
        console.log("AAVE Pool:", aavePool);
        console.log("====================================");
        
        // Fund the contract with initial gas (0.05 ETH)
        if (address(this).balance >= 0.05 ether) {
            (bool success,) = address(mevBot).call{value: 0.05 ether}("");
            require(success, "Failed to fund contract");
            console.log("Funded contract with 0.05 ETH for gas");
        }
        
        vm.stopBroadcast();
        
        // Write deployment info to file
        string memory json = string(
            abi.encodePacked(
                '{\n',
                '  "contract_address": "', vm.toString(address(mevBot)), '",\n',
                '  "owner": "', vm.toString(mevBot.owner()), '",\n',
                '  "weth": "', vm.toString(weth), '",\n',
                '  "balancer_vault": "', vm.toString(balancerVault), '",\n',
                '  "aave_pool": "', vm.toString(aavePool), '",\n',
                '  "deployed_at": "', vm.toString(block.timestamp), '"\n',
                '}'
            )
        );
        
        vm.writeFile("./deployment.json", json);
        console.log("");
        console.log("Deployment info saved to deployment.json");
        console.log("");
        console.log("====================================");
        console.log("NEXT STEPS:");
        console.log("====================================");
        console.log("1. Update .env file:");
        console.log("   CONTRACT_ADDRESS=", address(mevBot));
        console.log("");
        console.log("2. Verify contract on Etherscan:");
        console.log("   forge verify-contract", address(mevBot), "contracts/MevBotUltra.sol:MevBotUltra --chain mainnet");
        console.log("");
        console.log("3. Fund contract with operating capital (recommended: 1-5 ETH)");
        console.log("====================================");
    }
}
