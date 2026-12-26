// SPDX-License-Identifier: MIT
pragma solidity ^0.8.30;

import { ConstructorCalls } from "./ConstructorCalls.sol";

/// Creates a `ConstructorCalls` contract whenever it receives value, and passes the value on to
/// it. What the new contract does in its constructor is set when this contract is deployed.
contract ConstructorCallsFactory {
    address target;
    bytes[] calls;
    bool die;
    address payable beneficiary;

    constructor(address _target, bytes[] memory _calls, bool _die, address payable _beneficiary) {
        target = _target;
        for (uint256 i = 0; i < _calls.length; i++) {
            calls.push(_calls[i]);
        }
        die = _die;
        beneficiary = _beneficiary;
    }

    receive() external payable {
        new ConstructorCalls{value: msg.value}(target, calls, die, beneficiary);
    }
}
