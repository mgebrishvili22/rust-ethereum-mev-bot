// SPDX-License-Identifier: MIT
pragma solidity ^0.8.19;

/// @title CoinbasePay - Forwards ETH to block.coinbase for MEV builder bribes
contract CoinbasePay {
    /// @notice Forwards all received ETH to the current block's coinbase (builder)
    function bribe() external payable {
        (bool success,) = block.coinbase.call{value: msg.value}("");
        require(success, "coinbase transfer failed");
    }

    /// @notice Fallback also forwards to coinbase
    receive() external payable {
        (bool success,) = block.coinbase.call{value: msg.value}("");
        require(success, "coinbase transfer failed");
    }
}