// SPDX-License-Identifier: MIT
pragma solidity ^0.8.20;

import "forge-std/Script.sol";
import "../contracts/MevBot.sol";

/// @title Deploy Script for MevBot
/// @notice Foundry deployment script with verification
contract DeployMevBot is Script {
    function run() external {
        // Load environment variables
        uint256 deployerPrivateKey = vm.envUint("PRIVATE_KEY");
        address weth = vm.envAddress("WETH_ADDRESS");
        address balancerVault = vm.envAddress("BALANCER_VAULT");
        
        // Start broadcasting transactions
        vm.startBroadcast(deployerPrivateKey);
        
        // Deploy MevBot contract
        MevBot mevBot = new MevBot(weth, balancerVault);
        
        console.log("====================================");
        console.log("MevBot deployed to:", address(mevBot));
        console.log("Owner:", mevBot.owner());
        console.log("WETH:", mevBot.WETH());
        console.log("Balancer Vault:", mevBot.BALANCER_VAULT());
        console.log("====================================");
        
        // Fund the contract with 0.1 ETH for initial gas
        (bool success,) = address(mevBot).call{value: 0.1 ether}("");
        require(success, "Failed to fund contract");
        
        console.log("Funded contract with 0.1 ETH");
        
        vm.stopBroadcast();
        
        // Write deployment info to file
        string memory json = string(
            abi.encodePacked(
                '{"mevBot":"', vm.toString(address(mevBot)), '",',
                '"owner":"', vm.toString(mevBot.owner()), '",',
                '"weth":"', vm.toString(weth), '",',
                '"balancerVault":"', vm.toString(balancerVault), '"}'
            )
        );
        
        vm.writeFile("./deployment.json", json);
        console.log("Deployment info written to deployment.json");
    }
}
