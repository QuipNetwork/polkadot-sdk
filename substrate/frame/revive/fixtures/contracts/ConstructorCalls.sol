// SPDX-License-Identifier: MIT
pragma solidity ^0.8.30;

/// Makes calls in its constructor and then optionally deletes itself, all in the transaction that
/// creates it.
contract ConstructorCalls {
    constructor(address target, bytes[] memory calls, bool die, address payable beneficiary)
        payable
    {
        for (uint256 i = 0; i < calls.length; i++) {
            (bool ok, ) = target.call(calls[i]);
            require(ok, "call failed");
        }
        if (die) {
            selfdestruct(beneficiary);
        }
    }
}
