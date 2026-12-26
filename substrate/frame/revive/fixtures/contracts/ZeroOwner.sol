// SPDX-License-Identifier: MIT

pragma solidity ^0.8.20;

/// A contract whose ownership was renounced to the zero address.
contract ZeroOwner {
    address public owner;
    bool public ownerCalled;

    error NotOwner(address caller);

    function ownerOnly() external {
        if (msg.sender != owner) {
            revert NotOwner(msg.sender);
        }
        ownerCalled = true;
    }
}
