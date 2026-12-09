// SPDX-License-Identifier: MIT
pragma solidity ^0.8.24;

interface IERC20 {
    function transferFrom(address from, address to, uint256 amount) external returns (bool);
    function transfer(address to, uint256 amount) external returns (bool);
}

/**
 * @title PenumbraV2BridgeVault
 * @notice Minimal, auditable EVM deposit & withdrawal vault for Penumbra v2
 *         (deployed first on BNB Smart Chain Testnet chainId=97; identical
 *         bytecode deploys cleanly to Base Sepolia, Arbitrum Sepolia, and Ethereum Sepolia).
 *
 * Inbound:
 *   Users call `depositNative(recipientPqAddr)` or `depositErc20(token, amount, recipientPqAddr)`.
 *   `pd` verifies the finalized receipt (`eth_getTransactionReceipt` + `eth_blockNumber`) and
 *   mints shielded assets inside `penumbra-2` once > 2/3 validator stake attests.
 *
 * Outbound:
 *   Penumbra validators post the finalized QMDB BLAKE3 MMR root via `updateQmdbRoot`, and
 *   release funds via `releaseWithdrawal` guarded by sequence replay protection.
 */
contract PenumbraV2BridgeVault {
    address public guardian;
    bytes32 public latestQmdbRoot;
    uint64 public latestPenumbraHeight;
    uint64 public depositNonce;

    mapping(address => bool) public allowedTokens;
    mapping(uint64 => bool) public executedWithdrawals;

    event ShieldedDeposit(
        uint256 indexed chainId,
        address indexed token,
        address indexed sender,
        uint256 amount,
        bytes32 recipientPqAddr,
        uint64 nonce
    );

    event QmdbRootUpdated(uint64 indexed penumbraHeight, bytes32 indexed qmdbRoot);

    event ShieldedWithdrawalReleased(
        uint64 indexed sequence,
        address indexed token,
        address indexed recipient,
        uint256 amount,
        bytes32 qmdbRoot
    );

    error OnlyGuardian();
    error ZeroAmount();
    error ZeroRecipient();
    error TokenNotAllowed();
    error WithdrawalAlreadyExecuted();
    error TransferFailed();

    modifier onlyGuardian() {
        if (msg.sender != guardian) revert OnlyGuardian();
        _;
    }

    constructor(address _guardian) {
        guardian = _guardian == address(0) ? msg.sender : _guardian;
    }

    function setAllowedToken(address token, bool allowed) external onlyGuardian {
        allowedTokens[token] = allowed;
    }

    function transferGuardian(address nextGuardian) external onlyGuardian {
        if (nextGuardian == address(0)) revert ZeroRecipient();
        guardian = nextGuardian;
    }

    /**
     * @notice Deposit native coin (BNB on BSC, ETH on Base/Arbitrum/Ethereum) into Penumbra v2.
     */
    function depositNative(bytes32 recipientPqAddr) external payable returns (uint64 nonce) {
        if (msg.value == 0) revert ZeroAmount();
        if (recipientPqAddr == bytes32(0)) revert ZeroRecipient();
        nonce = ++depositNonce;
        emit ShieldedDeposit(block.chainid, address(0), msg.sender, msg.value, recipientPqAddr, nonce);
    }

    /**
     * @notice Deposit an allowlisted ERC-20 (USDC / USDT / etc.) into Penumbra v2.
     */
    function depositErc20(address token, uint256 amount, bytes32 recipientPqAddr) external returns (uint64 nonce) {
        if (!allowedTokens[token]) revert TokenNotAllowed();
        if (amount == 0) revert ZeroAmount();
        if (recipientPqAddr == bytes32(0)) revert ZeroRecipient();
        bool ok = IERC20(token).transferFrom(msg.sender, address(this), amount);
        if (!ok) revert TransferFailed();
        nonce = ++depositNonce;
        emit ShieldedDeposit(block.chainid, token, msg.sender, amount, recipientPqAddr, nonce);
    }

    /**
     * @notice Commit the latest Simplex-finalized Penumbra v2 QMDB BLAKE3 MMR root.
     */
    function updateQmdbRoot(uint64 penumbraHeight, bytes32 qmdbRoot) external onlyGuardian {
        require(penumbraHeight >= latestPenumbraHeight, "stale height");
        latestPenumbraHeight = penumbraHeight;
        latestQmdbRoot = qmdbRoot;
        emit QmdbRootUpdated(penumbraHeight, qmdbRoot);
    }

    /**
     * @notice Release a Penumbra v2 outbound withdrawal backed by `latestQmdbRoot`.
     */
    function releaseWithdrawal(
        uint64 sequence,
        address token,
        address payable recipient,
        uint256 amount,
        bytes32 qmdbRoot
    ) external onlyGuardian {
        if (executedWithdrawals[sequence]) revert WithdrawalAlreadyExecuted();
        if (recipient == address(0)) revert ZeroRecipient();
        if (amount == 0) revert ZeroAmount();
        require(qmdbRoot == latestQmdbRoot, "root mismatch");
        executedWithdrawals[sequence] = true;

        if (token == address(0)) {
            (bool ok, ) = recipient.call{value: amount}("");
            if (!ok) revert TransferFailed();
        } else {
            bool ok = IERC20(token).transfer(recipient, amount);
            if (!ok) revert TransferFailed();
        }
        emit ShieldedWithdrawalReleased(sequence, token, recipient, amount, qmdbRoot);
    }

    receive() external payable {
        uint64 nonce = ++depositNonce;
        emit ShieldedDeposit(
            block.chainid,
            address(0),
            msg.sender,
            msg.value,
            bytes32(uint256(uint160(msg.sender))),
            nonce
        );
    }
}
