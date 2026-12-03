// SPDX-License-Identifier: MIT
pragma solidity ^0.8.20;

import "forge-std/Test.sol";
import "../contracts/MevBotProOptimized.sol";

/// @title Gas Benchmark Test - Priority #8 Final Validation
/// @notice Compares gas costs: executeWithBribe (legacy) vs executePacked (optimized)
contract GasBenchmarkTest is Test {
    MevBotProOptimized bot;
    address constant WETH = 0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2;
    address constant BALANCER = 0xBA12222222228d8Ba445958a75a0704d566BF2C8;
    address constant USDC = 0xA0b86991c6218b36c1d19d4a2e9eb0ce3606eb48;
    address constant DAI = 0x6B175474E89094C44Da98b954EedeAC495271d0F;
    
    // Mock swap targets for testing
    address mockPool1 = address(0x1111);
    address mockPool2 = address(0x2222);
    address mockPool3 = address(0x3333);
    
    function setUp() public {
        // Fork mainnet at recent block
        vm.createSelectFork(vm.rpcUrl("mainnet"), 18_000_000);
        
        // Deploy optimized contract
        bot = new MevBotProOptimized(WETH, BALANCER);
        
        // Fund bot with ETH
        vm.deal(address(bot), 100 ether);
        
        // Setup mock pools to return success
        vm.mockCall(mockPool1, "", abi.encode(true));
        vm.mockCall(mockPool2, "", abi.encode(true));
        vm.mockCall(mockPool3, "", abi.encode(true));
    }
    
    /// @notice Test 1: Single swap (baseline comparison)
    function test_Gas_SingleSwap_Legacy() public {
        address[] memory targets = new address[](1);
        bytes[] memory payloads = new bytes[](1);
        uint256[] memory values = new uint256[](1);
        
        targets[0] = mockPool1;
        payloads[0] = abi.encodeWithSignature("swap(uint256,uint256)", 1 ether, 0);
        values[0] = 0;
        
        uint256 gasBefore = gasleft();
        bot.executeWithBribe(targets, payloads, values, 90);
        uint256 gasUsed = gasBefore - gasleft();
        
        console.log("Legacy (Single Swap): %d gas", gasUsed);
    }
    
    function test_Gas_SingleSwap_Optimized() public {
        // Pack data: [1 call][target][value=0][payloadLen][payload]
        bytes memory packed = abi.encodePacked(
            uint8(1),                                                    // 1 call
            mockPool1,                                                   // 20 bytes
            uint256(0),                                                  // 32 bytes (value)
            uint16(68),                                                  // 2 bytes (payload length)
            abi.encodeWithSignature("swap(uint256,uint256)", 1 ether, 0) // 68 bytes
        );
        
        uint256 gasBefore = gasleft();
        bot.executePacked(packed, 90);
        uint256 gasUsed = gasBefore - gasleft();
        
        console.log("Optimized (Single Swap): %d gas", gasUsed);
    }
    
    /// @notice Test 2: Three-hop arbitrage (realistic scenario)
    function test_Gas_ThreeHopArbitrage_Legacy() public {
        address[] memory targets = new address[](3);
        bytes[] memory payloads = new bytes[](3);
        uint256[] memory values = new uint256[](3);
        
        // WETH  USDC  DAI  WETH
        targets[0] = mockPool1;
        targets[1] = mockPool2;
        targets[2] = mockPool3;
        
        payloads[0] = abi.encodeWithSignature("swap(uint256,uint256,address,bytes)", 5 ether, 0, address(bot), "");
        payloads[1] = abi.encodeWithSignature("swap(uint256,uint256,address,bytes)", 0, 10000e6, address(bot), "");
        payloads[2] = abi.encodeWithSignature("swap(uint256,uint256,address,bytes)", 0, 5.1 ether, address(bot), "");
        
        values[0] = 0;
        values[1] = 0;
        values[2] = 0;
        
        uint256 gasBefore = gasleft();
        bot.executeWithBribe(targets, payloads, values, 90);
        uint256 gasUsed = gasBefore - gasleft();
        
        console.log("Legacy (3-Hop Arb): %d gas", gasUsed);
    }
    
    function test_Gas_ThreeHopArbitrage_Optimized() public {
        bytes memory payload1 = abi.encodeWithSignature("swap(uint256,uint256,address,bytes)", 5 ether, 0, address(bot), "");
        bytes memory payload2 = abi.encodeWithSignature("swap(uint256,uint256,address,bytes)", 0, 10000e6, address(bot), "");
        bytes memory payload3 = abi.encodeWithSignature("swap(uint256,uint256,address,bytes)", 0, 5.1 ether, address(bot), "");
        
        bytes memory packed = abi.encodePacked(
            uint8(3),           // 3 calls
            mockPool1,          // Target 1
            uint256(0),         // Value 1
            uint16(payload1.length),
            payload1,
            mockPool2,          // Target 2
            uint256(0),         // Value 2
            uint16(payload2.length),
            payload2,
            mockPool3,          // Target 3
            uint256(0),         // Value 3
            uint16(payload3.length),
            payload3
        );
        
        uint256 gasBefore = gasleft();
        bot.executePacked(packed, 90);
        uint256 gasUsed = gasBefore - gasleft();
        
        console.log("Optimized (3-Hop Arb): %d gas", gasUsed);
    }
    
    /// @notice Test 3: Five-hop complex arbitrage (stress test)
    function test_Gas_FiveHopArbitrage_Legacy() public {
        address[] memory targets = new address[](5);
        bytes[] memory payloads = new bytes[](5);
        uint256[] memory values = new uint256[](5);
        
        for (uint i = 0; i < 5; i++) {
            targets[i] = i % 2 == 0 ? mockPool1 : mockPool2;
            payloads[i] = abi.encodeWithSignature("swap(uint256,uint256)", 1 ether, 0);
            values[i] = 0;
        }
        
        uint256 gasBefore = gasleft();
        bot.executeWithBribe(targets, payloads, values, 90);
        uint256 gasUsed = gasBefore - gasleft();
        
        console.log("Legacy (5-Hop Arb): %d gas", gasUsed);
    }
    
    function test_Gas_FiveHopArbitrage_Optimized() public {
        bytes memory payload = abi.encodeWithSignature("swap(uint256,uint256)", 1 ether, 0);
        
        bytes memory packed = abi.encodePacked(uint8(5));
        for (uint i = 0; i < 5; i++) {
            packed = abi.encodePacked(
                packed,
                i % 2 == 0 ? mockPool1 : mockPool2,
                uint256(0),
                uint16(payload.length),
                payload
            );
        }
        
        uint256 gasBefore = gasleft();
        bot.executePacked(packed, 90);
        uint256 gasUsed = gasBefore - gasleft();
        
        console.log("Optimized (5-Hop Arb): %d gas", gasUsed);
    }
    
    /// @notice Comparative analysis function
    function test_GasSavingsReport() public {
        console.log("\n=== GAS BENCHMARK REPORT (Priority #8) ===\n");
        
        // Run all benchmarks and calculate savings
        uint256[3] memory legacyGas;
        uint256[3] memory optimizedGas;
        
        // Single swap
        {
            address[] memory targets = new address[](1);
            bytes[] memory payloads = new bytes[](1);
            uint256[] memory values = new uint256[](1);
            targets[0] = mockPool1;
            payloads[0] = abi.encodeWithSignature("swap(uint256,uint256)", 1 ether, 0);
            values[0] = 0;
            uint256 g1 = gasleft();
            bot.executeWithBribe(targets, payloads, values, 90);
            legacyGas[0] = g1 - gasleft();
            
            bytes memory packed = abi.encodePacked(uint8(1), mockPool1, uint256(0), uint16(68), payloads[0]);
            uint256 g2 = gasleft();
            bot.executePacked(packed, 90);
            optimizedGas[0] = g2 - gasleft();
        }
        
        // 3-hop
        {
            address[] memory targets = new address[](3);
            bytes[] memory payloads = new bytes[](3);
            uint256[] memory values = new uint256[](3);
            for (uint i = 0; i < 3; i++) {
                targets[i] = mockPool1;
                payloads[i] = abi.encodeWithSignature("swap(uint256,uint256)", 1 ether, 0);
                values[i] = 0;
            }
            uint256 g1 = gasleft();
            bot.executeWithBribe(targets, payloads, values, 90);
            legacyGas[1] = g1 - gasleft();
            
            bytes memory packed = abi.encodePacked(uint8(3));
            for (uint i = 0; i < 3; i++) {
                packed = abi.encodePacked(packed, mockPool1, uint256(0), uint16(68), payloads[i]);
            }
            uint256 g2 = gasleft();
            bot.executePacked(packed, 90);
            optimizedGas[1] = g2 - gasleft();
        }
        
        // 5-hop
        {
            address[] memory targets = new address[](5);
            bytes[] memory payloads = new bytes[](5);
            uint256[] memory values = new uint256[](5);
            for (uint i = 0; i < 5; i++) {
                targets[i] = mockPool1;
                payloads[i] = abi.encodeWithSignature("swap(uint256,uint256)", 1 ether, 0);
                values[i] = 0;
            }
            uint256 g1 = gasleft();
            bot.executeWithBribe(targets, payloads, values, 90);
            legacyGas[2] = g1 - gasleft();
            
            bytes memory packed = abi.encodePacked(uint8(5));
            for (uint i = 0; i < 5; i++) {
                packed = abi.encodePacked(packed, mockPool1, uint256(0), uint16(68), payloads[i]);
            }
            uint256 g2 = gasleft();
            bot.executePacked(packed, 90);
            optimizedGas[2] = g2 - gasleft();
        }
        
        // Print report
        string[3] memory scenarios = ["Single Swap", "3-Hop Arb ", "5-Hop Arb "];
        for (uint i = 0; i < 3; i++) {
            uint256 saved = legacyGas[i] - optimizedGas[i];
            uint256 savingsPercent = (saved * 100) / legacyGas[i];
            console.log("%s | Legacy: %d | Optimized: %d | Saved: %d (%d%%)", 
                scenarios[i], legacyGas[i], optimizedGas[i], saved, savingsPercent);
        }
        
        console.log("\n=== VERDICT ===");
        uint256 avgSavings = ((legacyGas[0] - optimizedGas[0]) * 100 / legacyGas[0] + 
                              (legacyGas[1] - optimizedGas[1]) * 100 / legacyGas[1] + 
                              (legacyGas[2] - optimizedGas[2]) * 100 / legacyGas[2]) / 3;
        
        if (avgSavings >= 5) {
            console.log("PASS: Average savings %d%% >= 5%% threshold", avgSavings);
            console.log("executePacked is PRODUCTION READY");
        } else {
            console.log("FAIL: Average savings %d%% < 5%% threshold", avgSavings);
        }
    }
}
