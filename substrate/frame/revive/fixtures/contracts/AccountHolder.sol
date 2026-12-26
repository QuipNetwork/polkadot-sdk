// SPDX-License-Identifier: MIT
pragma solidity ^0.8.30;

/// A contract that does what tests of its account need: it takes value, grows and shrinks its
/// storage, sends value on, and deletes itself.
contract AccountHolder {
    /// Constructor mode: the contract stays.
    uint8 public constant MODE_STAY = 0;
    /// Constructor mode: the contract deletes itself and sends its balance to the beneficiary.
    uint8 public constant MODE_DIE = 1;

    mapping(uint256 => uint256) slots;

    /// Any `mode` other than `MODE_STAY` and `MODE_DIE` reverts.
    constructor(uint8 mode, address payable beneficiary) payable {
        if (mode == MODE_DIE) {
            selfdestruct(beneficiary);
        }
        require(mode == MODE_STAY, "invalid mode");
    }

    receive() external payable {}

    /// Take value and revert.
    function reject() external payable {
        revert("rejected");
    }

    /// Occupy the storage slots `first` to `first + count - 1`.
    function store(uint256 first, uint256 count) external payable {
        for (uint256 i = 0; i < count; i++) {
            slots[first + i] = 1;
        }
    }

    /// Free the storage slots `first` to `first + count - 1`.
    function clear(uint256 first, uint256 count) external {
        for (uint256 i = 0; i < count; i++) {
            delete slots[first + i];
        }
    }

    /// Free the storage slots `first` to `first + count - 1`, then send `value` to `to`. Returns
    /// whether the value call succeeded.
    function clearAndSend(uint256 first, uint256 count, address payable to, uint256 value)
        external
        returns (bool ok)
    {
        for (uint256 i = 0; i < count; i++) {
            delete slots[first + i];
        }
        (ok, ) = to.call{value: value}("");
    }

    /// Delete the contract and send its balance to `beneficiary`.
    function die(address payable beneficiary) external {
        selfdestruct(beneficiary);
    }

    /// Call `target` with `data` as this contract. If the call fails, this call reverts with the
    /// data the failed call returned.
    function forward(address target, bytes calldata data) external {
        (bool ok, bytes memory returnData) = target.call(data);
        if (!ok) {
            assembly {
                revert(add(returnData, 0x20), mload(returnData))
            }
        }
    }
}
