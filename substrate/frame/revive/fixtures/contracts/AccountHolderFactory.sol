// SPDX-License-Identifier: MIT
pragma solidity ^0.8.30;

import { AccountHolder } from "./AccountHolder.sol";

/// Creates `AccountHolder` contracts and sends value, so that tests can observe what nested
/// instantiations and transfers do to the accounts involved.
contract AccountHolderFactory {
    constructor() payable {}

    receive() external payable {}

    /// Create `count` contracts with `mode` and pass `value` to each of them.
    function create(uint256 count, uint256 value, uint8 mode, address payable beneficiary)
        external
        returns (address[] memory created)
    {
        created = new address[](count);
        for (uint256 i = 0; i < count; i++) {
            created[i] = address(new AccountHolder{value: value}(mode, beneficiary));
        }
    }

    /// Create a contract with `value` and delete it with a call in the same transaction.
    function createAndDelete(uint256 value, address payable beneficiary)
        external
        returns (address created)
    {
        AccountHolder holder = new AccountHolder{value: value}(0, beneficiary);
        holder.die(beneficiary);
        return address(holder);
    }

    /// Create a contract with `value` and make it call each of `targets` with the matching
    /// entry of `data`, all in the same transaction. If `deleteFirst` is set, the contract is
    /// deleted with a call before it makes its calls.
    function createAndForward(
        uint256 value,
        address payable beneficiary,
        bool deleteFirst,
        address[] calldata targets,
        bytes[] calldata data
    ) external returns (address created) {
        AccountHolder holder = new AccountHolder{value: value}(0, beneficiary);
        if (deleteFirst) {
            holder.die(beneficiary);
        }
        for (uint256 i = 0; i < targets.length; i++) {
            holder.forward(targets[i], data[i]);
        }
        return address(holder);
    }

    /// Try to create a contract with `mode` and `value`. Returns the zero address if the
    /// creation failed.
    function tryCreate(uint256 value, uint8 mode) external returns (address created) {
        try new AccountHolder{value: value}(mode, payable(address(0))) returns (
            AccountHolder holder
        ) {
            return address(holder);
        } catch {
            return address(0);
        }
    }

    /// Send `value` to `to`. Returns whether the transfer succeeded.
    function send(address payable to, uint256 value) external returns (bool ok) {
        (ok, ) = to.call{value: value}("");
    }

    /// A call that `run` makes.
    struct Step {
        address target;
        uint256 value;
        bytes data;
    }

    /// Make the calls of `steps` in order, as this contract. Returns which of them succeeded.
    function run(Step[] calldata steps) external returns (bool[] memory ok) {
        ok = runSteps(steps);
    }

    /// Make the calls of `steps` like `run` does, then revert.
    function runAndRevert(Step[] calldata steps) external {
        runSteps(steps);
        revert("reverted after the steps");
    }

    function runSteps(Step[] calldata steps) internal returns (bool[] memory ok) {
        ok = new bool[](steps.length);
        for (uint256 i = 0; i < steps.length; i++) {
            (ok[i], ) = steps[i].target.call{value: steps[i].value}(steps[i].data);
        }
    }
}
