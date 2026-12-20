// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

package com.jamesatomc.kanariapp.network

import android.util.Log
import com.jamesatomc.kanariapp.network.models.CallFunctionData
import com.jamesatomc.kanariapp.network.models.TransactionResult
import com.jamesatomc.kanariapp.wallet.KanariWallet
import com.jamesatomc.kanariapp.wallet.WalletRecord
import com.jamesatomc.kanariapp.wallet.WalletViewModel
import com.jamesatomc.kanariapp.wallet.zklogin.ZkLoginAuth
import com.jamesatomc.kanariapp.wallet.zklogin.ZkLoginTxSigner
import com.kanari.kanari_crypto.KanariCrypto
import java.util.Locale

internal suspend fun KanariClient.signAndSubmitCallFunction(
    wallet: KanariWallet,
    prepared: CallFunctionData
): TransactionResult? {
    val transaction = prepareCallTx(prepared)
    val signature = wallet.sign(transaction.hash)
    try {
        KanariCrypto.verifySignature(wallet.taggedAddress, transaction.hash, signature, wallet.curveType)
    } catch (e: Exception) {
        Log.w("KanariClient", "CallFunction local verify ignored: ${e.message}")
    }
    return submitCallFunction(
        transaction.normalized.copy(signature = signature.map { it.toInt() and 0xFF })
    )
}

internal suspend fun KanariClient.signAndSubmitCallFunctionZkLogin(
    session: ZkLoginAuth.Session,
    prepared: CallFunctionData
): TransactionResult? {
    val transaction = prepareCallTx(prepared.copy(sender = "ZkLogin:${session.address}"))
    val signature = ZkLoginTxSigner.sign(session, transaction.hash, System.currentTimeMillis() / 1000)
    return submitCallFunction(
        transaction.normalized.copy(signature = signature.map { it.toInt() and 0xFF })
    )
}

internal suspend fun KanariClient.signAndSubmitProgrammable(
    wallet: KanariWallet,
    prepared: ProgrammableTransactionData
): TransactionResult? {
    val transaction = prepareProgrammable(prepared)
    val signature = wallet.sign(transaction.hash)
    try {
        KanariCrypto.verifySignature(wallet.taggedAddress, transaction.hash, signature, wallet.curveType)
    } catch (e: Exception) {
        Log.w("KanariClient", "Programmable local verify ignored: ${e.message}")
    }
    return submitProgrammableTransaction(
        assembleSignedProgrammableBcsHex(transaction.txBcs, signature)
    )
}

internal suspend fun KanariClient.signAndSubmitProgrammableZkLogin(
    session: ZkLoginAuth.Session,
    prepared: ProgrammableTransactionData
): TransactionResult? {
    val transaction = prepareProgrammable(prepared)
    val signature = ZkLoginTxSigner.sign(session, transaction.hash, System.currentTimeMillis() / 1000)
    return submitProgrammableTransaction(
        assembleSignedProgrammableBcsHex(transaction.txBcs, signature)
    )
}

internal suspend fun WalletViewModel.submitWalletTransaction(
    record: WalletRecord,
    operation: String,
    build: suspend (sender: String) -> CallFunctionData,
    formatFailure: (String) -> String
): TransactionResult? {
    return try {
        val result = if (record.curveType == "ZkLogin") {
            val session = try {
                ZkLoginAuth.loadSession(getApplication(), record.address)
            } catch (_: Exception) {
                errorState.value = "No Google session for this wallet — sign in with Google from the Login screen first."
                return null
            }
            client.signAndSubmitCallFunctionZkLogin(
                session,
                build(session.address)
            )
        } else {
            val pin = unlockedPin ?: run {
                errorState.value = "Wallet is locked. Please unlock again."
                return null
            }
            val encryptedKey = record.privateKeyEncrypted ?: run {
                errorState.value = "Wallet missing private key"
                return null
            }
            val wallet = try {
                KanariWallet.fromPrivateKey(walletStorage.decrypt(encryptedKey, pin).encodeToByteArray(), record.curveType)
            } catch (e: Exception) {
                errorState.value = "Failed to unlock wallet: ${e.message}"
                return null
            }
            client.signAndSubmitCallFunction(wallet, build(wallet.taggedAddress))
        }
        if (result == null) {
            errorState.value = "$operation failed: RPC returned no transaction result."
        }
        result
    } catch (_: ZkLoginTxSigner.SessionExpiredException) {
        errorState.value = "Google session expired — open Login and sign in with Google again, then retry."
        null
    } catch (_: ZkLoginTxSigner.SessionIncompleteException) {
        errorState.value = "Google session file is from an old app version — sign in with Google again."
        null
    } catch (e: Exception) {
        errorState.value = formatFailure("$operation failed: ${e.message ?: "Unknown error"}")
        null
    }
}

/**
 * PTB counterpart of [submitWalletTransaction]: the build lambda
 * returns a server-prepared programmable transaction; signing and
 * submission go through the signed-BCS endpoint. For ZkLogin wallets
 * the build sender is the `ZkLogin:<address>` spelling so the BCS the
 * server signs over carries the ZkLogin sender the verifier expects.
 */
internal suspend fun WalletViewModel.submitWalletProgrammableTransaction(
    record: WalletRecord,
    operation: String,
    build: suspend (sender: String) -> ProgrammableTransactionData,
    formatFailure: (String) -> String
): TransactionResult? {
    return try {
        val result = if (record.curveType == "ZkLogin") {
            val session = try {
                ZkLoginAuth.loadSession(getApplication(), record.address)
            } catch (_: Exception) {
                errorState.value = "No Google session for this wallet — sign in with Google from the Login screen first."
                return null
            }
            client.signAndSubmitProgrammableZkLogin(
                session,
                build("ZkLogin:${session.address}")
            )
        } else {
            val pin = unlockedPin ?: run {
                errorState.value = "Wallet is locked. Please unlock again."
                return null
            }
            val encryptedKey = record.privateKeyEncrypted ?: run {
                errorState.value = "Wallet missing private key"
                return null
            }
            val wallet = try {
                KanariWallet.fromPrivateKey(walletStorage.decrypt(encryptedKey, pin).encodeToByteArray(), record.curveType)
            } catch (e: Exception) {
                errorState.value = "Failed to unlock wallet: ${e.message}"
                return null
            }
            client.signAndSubmitProgrammable(wallet, build(wallet.taggedAddress))
        }
        if (result == null) {
            errorState.value = "$operation failed: RPC returned no transaction result."
        }
        result
    } catch (_: ZkLoginTxSigner.SessionExpiredException) {
        errorState.value = "Google session expired — open Login and sign in with Google again, then retry."
        null
    } catch (_: ZkLoginTxSigner.SessionIncompleteException) {
        errorState.value = "Google session file is from an old app version — sign in with Google again."
        null
    } catch (e: Exception) {
        errorState.value = formatFailure("$operation failed: ${e.message ?: "Unknown error"}")
        null
    }
}

internal fun WalletViewModel.activeWalletOrError(): WalletRecord? =
    activeWallet.value ?: run {
        errorState.value = "No active wallet"
        null
    }

internal fun WalletViewModel.settleWalletTransaction(result: TransactionResult?): Boolean {
    if (result == null) return false

    val status = result.status.lowercase(Locale.US)
    val success = result.success ||
        status == "success" || status == "executed" ||
        status == "committed" || status == "pending" ||
        status == "simulated_pending"

    return if (success) {
        errorState.value = null
        refreshBalanceAfterSend()
        true
    } else {
        val message = result.errorMessage ?: "Transaction failed (Status: ${result.status})"
        errorState.value = mapTransferError(message)
        false
    }
}
