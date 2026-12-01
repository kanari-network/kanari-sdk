package com.jamesatomc.kanariapp.wallet

import android.app.Application
import android.content.Context
import androidx.lifecycle.AndroidViewModel
import androidx.lifecycle.viewModelScope
import com.jamesatomc.kanariapp.network.KanariClient
import com.jamesatomc.kanariapp.network.models.AccountInfo
import com.jamesatomc.kanariapp.network.models.TokenBalance
import com.jamesatomc.kanariapp.network.models.TransactionDetails
import com.jamesatomc.kanariapp.network.models.KanariEnvironment
import com.jamesatomc.kanariapp.ui.theme.ThemeMode
import com.jamesatomc.kanariapp.wallet.zklogin.ZkLoginAuth
import com.jamesatomc.kanariapp.wallet.zklogin.ZkLoginTxSigner
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import androidx.core.content.edit

class WalletViewModel(application: Application) : AndroidViewModel(application) {
    internal val walletStorage = WalletStorage(application)

    private val _wallets = MutableStateFlow<List<WalletRecord>>(emptyList())
    val wallets: StateFlow<List<WalletRecord>> = _wallets.asStateFlow()

    private val _activeWallet = MutableStateFlow<WalletRecord?>(null)
    val activeWallet: StateFlow<WalletRecord?> = _activeWallet.asStateFlow()

    private val _accountInfo = MutableStateFlow<AccountInfo?>(null)
    val accountInfo: StateFlow<AccountInfo?> = _accountInfo.asStateFlow()

    private val _tokenBalances = MutableStateFlow<List<TokenBalance>>(emptyList())
    val tokenBalances: StateFlow<List<TokenBalance>> = _tokenBalances.asStateFlow()

    private val _transactions = MutableStateFlow<List<TransactionDetails>>(emptyList())
    val transactions: StateFlow<List<TransactionDetails>> = _transactions.asStateFlow()

    private val _ownedNfts = MutableStateFlow<List<com.jamesatomc.kanariapp.network.models.OwnedNft>>(emptyList())
    private val _ownedKrc1155Balances =
        MutableStateFlow<List<com.jamesatomc.kanariapp.network.models.OwnedKrc1155Balance>>(emptyList())
    val ownedNfts: StateFlow<List<com.jamesatomc.kanariapp.network.models.OwnedNft>> = _ownedNfts.asStateFlow()
    val ownedKrc1155Balances: StateFlow<List<com.jamesatomc.kanariapp.network.models.OwnedKrc1155Balance>> =
        _ownedKrc1155Balances.asStateFlow()

    private val _isLoading = MutableStateFlow(value = false)
    val isLoading: StateFlow<Boolean> = _isLoading.asStateFlow()

    internal val _error = MutableStateFlow<String?>(null)
    val error: StateFlow<String?> = _error.asStateFlow()

    private val _environment = MutableStateFlow(KanariEnvironment.dev)
    val environment: StateFlow<KanariEnvironment> = _environment.asStateFlow()

    private val _isUnlocked = MutableStateFlow(false)
    val isUnlocked: StateFlow<Boolean> = _isUnlocked.asStateFlow()

    private var _unlockedPin: String? = null
    val unlockedPin: String? get() = _unlockedPin

    internal var client = KanariClient(_environment.value)
    private var balanceRefreshGeneration = 0L

    private val prefs = application.getSharedPreferences("kanari_prefs", Context.MODE_PRIVATE)
    private val walletMutationMutex = Mutex()

    private val _themeMode = MutableStateFlow(loadThemeMode())
    val themeMode: StateFlow<ThemeMode> = _themeMode.asStateFlow()

    private val _biometricEnabled = MutableStateFlow(false)
    val biometricEnabled: StateFlow<Boolean> = _biometricEnabled.asStateFlow()

    private fun loadThemeMode(): ThemeMode {
        val saved = prefs.getString("theme_mode", ThemeMode.SYSTEM.name) ?: ThemeMode.SYSTEM.name
        return try {
            ThemeMode.valueOf(saved)
        } catch (_: Exception) {
            ThemeMode.SYSTEM
        }
    }

    fun setThemeMode(mode: ThemeMode) {
        _themeMode.value = mode
        prefs.edit { putString("theme_mode", mode.name) }
    }

    init {
        viewModelScope.launch {
            _biometricEnabled.value = walletStorage.isBiometricEnabled()
        }
        loadWallets()
    }

    companion object {
        private const val KEY_ACTIVE_WALLET_ID = "active_wallet_id"
    }

    fun loadWallets() {
        viewModelScope.launch {
            walletMutationMutex.withLock {
                _isLoading.value = true
                try {
                    val records = walletStorage.loadWallets()
                    _wallets.value = records
                    if (records.isNotEmpty() && (_activeWallet.value == null)) {
                        val savedId = prefs.getString(KEY_ACTIVE_WALLET_ID, null)
                        _activeWallet.value = records.firstOrNull { it.id == savedId } ?: records.first()
                    }
                } catch (e: Exception) {
                    android.util.Log.e("WalletViewModel", "CRITICAL: Failed to load wallets", e)
                    // Inform the UI about the corruption/error
                    _error.value = "Wallet storage is unreadable. You may need to re-import your wallets."
                    _wallets.value = emptyList()
                }
                _isLoading.value = false
            }
        }
    }

    fun setEnvironment(env: KanariEnvironment) {
        _environment.value = env
        client = KanariClient(env)
        refreshBalance()
    }

    fun refreshBalance() {
        val selectedWallet = _activeWallet.value ?: return
        val requestGeneration = ++balanceRefreshGeneration
        viewModelScope.launch {
            _isLoading.value = true
            _error.value = null

            try {
                // Keep the response local until all queries finish. A slower
                // request for the previously selected wallet must never
                // overwrite the currently selected wallet's assets.
                val info = client.getAccount(selectedWallet.address)
                val balances = client.getAllBalances(selectedWallet.address)
                val txs = client.getAllTransactions(selectedWallet.address)
                val nfts = client.getOwnedNfts(selectedWallet.address)
                val krc1155Balances = client.getOwnedKrc1155Balances(selectedWallet.address)

                if (requestGeneration == balanceRefreshGeneration &&
                    _activeWallet.value?.id == selectedWallet.id
                ) {
                    _accountInfo.value = info
                    _tokenBalances.value = balances
                    _transactions.value = txs
                    _ownedNfts.value = nfts
                    _ownedKrc1155Balances.value = krc1155Balances
                }
            } catch (e: Exception) {
                if (requestGeneration == balanceRefreshGeneration &&
                    _activeWallet.value?.id == selectedWallet.id
                ) {
                    // Ignore "Owner not found" as a hard error for new wallets.
                    if (e.message?.contains("Owner not found", ignoreCase = true) == true) {
                        _accountInfo.value = null
                        _tokenBalances.value = emptyList()
                        _transactions.value = emptyList()
                        _ownedNfts.value = emptyList()
                        _ownedKrc1155Balances.value = emptyList()
                    } else {
                        _error.value = "Failed to refresh balance: ${e.message}"
                    }
                }
            }
            if (requestGeneration == balanceRefreshGeneration) {
                _isLoading.value = false
            }
        }
    }

    /**
     * Refresh after a successful send. The submit RPC returns while the
     * transaction is still pending, so one immediate refresh reads pre-send
     * numbers and the wallet screen looks stale until something else
     * re-queries. Poll a few times so balances, history and NFT lists settle
     * on-chain without the user having to switch screens.
     */
    fun refreshBalanceAfterSend() {
        viewModelScope.launch {
            refreshBalance()
            repeat(5) {
                delay(2_000L)
                refreshBalance()
            }
        }
    }

    fun switchWallet(record: WalletRecord) {
        if (_activeWallet.value?.id == record.id) return
        _activeWallet.value = record
        prefs.edit { putString(KEY_ACTIVE_WALLET_ID, record.id) }
        _accountInfo.value = null
        _tokenBalances.value = emptyList()
        _transactions.value = emptyList()
        _ownedNfts.value = emptyList()
        _ownedKrc1155Balances.value = emptyList()
        refreshBalance()
    }

    suspend fun unlock(pin: String): Boolean {
        // Session-only wallets (zkLogin) hold no PIN-encrypted secrets, so any
        // PIN unlocks if no key-based wallet exists. Real key wallets always
        // require the exact PIN.
        val verified = walletStorage.verifyPin(pin) ||
                (!walletStorage.hasPin() && !walletStorage.hasSecrets())
        if (verified) {
            _unlockedPin = pin
            _isUnlocked.value = true
            // Sync biometric PIN if biometric is enabled (like kanari_pay)
            if (walletStorage.isBiometricEnabled()) {
                try {
                    walletStorage.saveBiometricPin(pin)
                } catch (_: Exception) {
                }
            }
            loadWallets()
            return true
        }
        return false
    }

    suspend fun unlockWithBiometric(): Boolean {
        val pin = walletStorage.getBiometricPin() ?: return false
        return unlock(pin)
    }

    suspend fun revealPrivateKeyWithBiometric(record: WalletRecord): String? {
        val pin = walletStorage.getBiometricPin() ?: return null
        return revealPrivateKey(record, pin)
    }

    suspend fun revealMnemonicWithBiometric(record: WalletRecord): String? {
        val pin = walletStorage.getBiometricPin() ?: return null
        return revealMnemonic(record, pin)
    }

    suspend fun verifyPin(pin: String): Boolean = walletStorage.verifyPin(pin)

    /** True when the user has set an app PIN (gate sensitive flows behind it). */
    suspend fun hasPin(): Boolean = try {
        walletStorage.hasPin()
    } catch (_: Exception) {
        false
    }

    suspend fun revealPrivateKey(record: WalletRecord, pin: String): String? {
        val enc = record.privateKeyEncrypted ?: return null
        return try {
            walletStorage.decrypt(enc, pin)
        } catch (_: Exception) {
            null
        }
    }

    suspend fun revealMnemonic(record: WalletRecord, pin: String): String? {
        val enc = record.mnemonicEncrypted ?: return null
        return try {
            walletStorage.decrypt(enc, pin)
        } catch (_: Exception) {
            null
        }
    }

    suspend fun isBiometricEnabled(): Boolean = walletStorage.isBiometricEnabled()

    suspend fun setBiometricEnabled(enabled: Boolean): Boolean {
        if (enabled) {
            val pin = unlockedPin ?: return false
            walletStorage.saveBiometricPin(pin)
        } else {
            walletStorage.clearBiometricPin()
            walletStorage.setBiometricEnabled(false)
        }
        _biometricEnabled.value = walletStorage.isBiometricEnabled()
        return true
    }

    suspend fun changePin(oldPin: String, newPin: String): Boolean {
        if (!walletStorage.verifyPin(oldPin)) return false
        if (newPin.length != 6 || !newPin.all { it.isDigit() }) return false
        try {
            val wallets = walletStorage.loadWallets()
            val reEncrypted = wallets.map { record ->
                val newPrivate = record.privateKeyEncrypted?.let {
                    try {
                        walletStorage.decrypt(it, oldPin)
                    } catch (_: Exception) {
                        null
                    }
                }?.let { walletStorage.encrypt(it, newPin) } ?: record.privateKeyEncrypted
                val newMnemonic = record.mnemonicEncrypted?.let {
                    try {
                        walletStorage.decrypt(it, oldPin)
                    } catch (_: Exception) {
                        null
                    }
                }?.let { walletStorage.encrypt(it, newPin) } ?: record.mnemonicEncrypted
                record.copy(privateKeyEncrypted = newPrivate, mnemonicEncrypted = newMnemonic)
            }
            walletStorage.saveWallets(reEncrypted)
            walletStorage.savePin(newPin)
            _unlockedPin = newPin
            if (walletStorage.isBiometricEnabled()) {
                walletStorage.saveBiometricPin(newPin)
            }
            _wallets.value = reEncrypted
            _activeWallet.value = reEncrypted.find { it.id == _activeWallet.value?.id } ?: reEncrypted.firstOrNull()
            return true
        } catch (_: Exception) {
            return false
        }
    }

    fun logout() {
        _activeWallet.value = null
        _accountInfo.value = null
        _wallets.value = emptyList()
    }

    fun deleteWallet(record: WalletRecord) {
        viewModelScope.launch {
            val current = _wallets.value.toMutableList()
            current.remove(record)
            walletStorage.saveWallets(current)
            _wallets.value = current
            if (record.curveType == "ZkLogin") {
                try {
                    ZkLoginAuth.sessionFile(getApplication(), record.address).delete()
                } catch (_: Exception) {
                }
            }
            if (_activeWallet.value?.id == record.id) {
                val next = current.firstOrNull()
                _activeWallet.value = next
                if (next != null) prefs.edit { putString(KEY_ACTIVE_WALLET_ID, next.id) }
                else prefs.edit { remove(KEY_ACTIVE_WALLET_ID) }
                refreshBalance()
            }
        }
    }

    suspend fun transfer(recipient: String, amount: ULong, tokenType: String = "0x2::kanari::KANARI"): Boolean {
        val record = _activeWallet.value ?: run {
            _error.value = "No active wallet"
            return false
        }
        // zkLogin wallets hold no encrypted secrets, so no PIN is required.
        val pin = unlockedPin

        return try {
            val isKanari = tokenType == "0x2::kanari::KANARI" ||
                    tokenType.lowercase(java.util.Locale.US) == "0x2::kanari::kanari" ||
                    tokenType.endsWith("::kanari::KANARI", ignoreCase = true)

            val result: com.jamesatomc.kanariapp.network.models.TransactionResult? =
                if (record.curveType == "ZkLogin") {
                    // No private key: sign with the on-device Google session.
                    val session = try {
                        ZkLoginAuth.loadSession(getApplication(), record.address)
                    } catch (_: Exception) {
                        _error.value =
                            "No Google session for this wallet — sign in with Google from the Login screen first."
                        return false
                    }
                    if (isKanari) client.transferZkLogin(session, recipient, amount)
                    else client.transferTokenZkLogin(session, recipient, tokenType, amount)
                } else {
                    val pin = pin ?: run {
                        _error.value = "Wallet is locked. Please unlock again."
                        return false
                    }
                    val privateKeyEncrypted = record.privateKeyEncrypted ?: run {
                        _error.value = "Wallet missing private key"
                        return false
                    }
                    val privateKey = walletStorage.decrypt(privateKeyEncrypted, pin)
                    val wallet = KanariWallet.fromPrivateKey(privateKey, record.curveType)
                    if (isKanari) {
                        client.transfer(wallet, recipient, amount)
                    } else {
                        // Generic fungible token transfer via kanari_buildTokenTransfer / kanari_callFunction
                        // Amount is already in token's smallest units (as per parseAmountToMist)
                        client.transferToken(wallet, recipient, tokenType, amount)
                    }
                }

            val status = result?.status?.lowercase(java.util.Locale.US)
            val isSuccess = result?.success == true ||
                    status == "success" || status == "executed" ||
                    status == "committed" || status == "pending" ||
                    status == "simulated_pending"

            if (isSuccess) {
                _error.value = null
                refreshBalanceAfterSend()
                true
            } else {
                val msg = result?.errorMessage ?: "Transaction failed (Status: ${result?.status})"
                _error.value = mapTransferError(msg)
                false
            }
        } catch (_: ZkLoginTxSigner.SessionExpiredException) {
            _error.value = "Google session expired — open Login and sign in with Google again, then retry the transfer."
            false
        } catch (_: ZkLoginTxSigner.SessionIncompleteException) {
            _error.value = "Google session file is from an old app version — sign in with Google again."
            false
        } catch (e: Exception) {
            _error.value = mapTransferError(e.message ?: "Unknown error")
            false
        }
    }

    /**
     * Send an owned NFT object ([objectId]) to [recipient]. Mirrors
     * [transfer]'s signing flows: key wallets sign with the decrypted key,
     * zkLogin wallets with the on-device Google session.
     */
    suspend fun sendNft(recipient: String, objectId: String): Boolean {
        val record = _activeWallet.value ?: run {
            _error.value = "No active wallet"
            return false
        }

        return try {
            val result: com.jamesatomc.kanariapp.network.models.TransactionResult? =
                if (record.curveType == "ZkLogin") {
                    val session = try {
                        ZkLoginAuth.loadSession(getApplication(), record.address)
                    } catch (_: Exception) {
                        _error.value =
                            "No Google session for this wallet — sign in with Google from the Login screen first."
                        return false
                    }
                    client.transferNftZkLogin(session, recipient, objectId)
                } else {
                    val pin = unlockedPin ?: run {
                        _error.value = "Wallet is locked. Please unlock again."
                        return false
                    }
                    val privateKeyEncrypted = record.privateKeyEncrypted ?: run {
                        _error.value = "Wallet missing private key"
                        return false
                    }
                    val privateKey = walletStorage.decrypt(privateKeyEncrypted, pin)
                    val wallet = KanariWallet.fromPrivateKey(privateKey, record.curveType)
                    if (!sameAccountAddress(wallet.address, record.address)) {
                        _error.value =
                            "This wallet's saved key does not match its address. Re-import the private key or recovery phrase for ${
                                record.address.take(
                                    14
                                )
                            }… before sending this NFT."
                        return false
                    }
                    client.transferNft(wallet, recipient, objectId)
                }

            val status = result?.status?.lowercase(java.util.Locale.US)
            val isSuccess = result?.success == true ||
                    status == "success" || status == "executed" ||
                    status == "committed" || status == "pending" ||
                    status == "simulated_pending"

            if (isSuccess) {
                _error.value = null
                refreshBalanceAfterSend()
                true
            } else {
                val msg = result?.errorMessage ?: "Transaction failed (Status: ${result?.status})"
                _error.value = mapTransferError(msg)
                false
            }
        } catch (_: ZkLoginTxSigner.SessionExpiredException) {
            _error.value = "Google session expired — open Login and sign in with Google again, then retry the transfer."
            false
        } catch (_: ZkLoginTxSigner.SessionIncompleteException) {
            _error.value = "Google session file is from an old app version — sign in with Google again."
            false
        } catch (e: Exception) {
            _error.value = mapTransferError(e.message ?: "Unknown error")
            false
        }
    }

    suspend fun sendKrc1155(recipient: String, tokenType: String, amount: Long): Boolean {
        val record = _activeWallet.value ?: run {
            _error.value = "No active wallet"
            return false
        }

        return try {
            val result: com.jamesatomc.kanariapp.network.models.TransactionResult? =
                if (record.curveType == "ZkLogin") {
                    val session = try {
                        ZkLoginAuth.loadSession(getApplication(), record.address)
                    } catch (_: Exception) {
                        _error.value =
                            "No Google session for this wallet — sign in with Google from the Login screen first."
                        return false
                    }
                    client.transferKrc1155ZkLogin(session, recipient, tokenType, amount)
                } else {
                    val pin = unlockedPin ?: run {
                        _error.value = "Wallet is locked. Please unlock again."
                        return false
                    }
                    val privateKeyEncrypted = record.privateKeyEncrypted ?: run {
                        _error.value = "Wallet missing private key"
                        return false
                    }
                    val privateKey = walletStorage.decrypt(privateKeyEncrypted, pin)
                    val wallet = KanariWallet.fromPrivateKey(privateKey, record.curveType)
                    if (!sameAccountAddress(wallet.address, record.address)) {
                        _error.value =
                            "This wallet's saved key does not match its address. Re-import the private key or recovery phrase for ${
                                record.address.take(
                                    14
                                )
                            }… before sending this KRC-1155 balance."
                        return false
                    }
                    client.transferKrc1155(wallet, recipient, tokenType, amount)
                }

            val status = result?.status?.lowercase(java.util.Locale.US)
            val isSuccess = result?.success == true ||
                    status == "success" || status == "executed" ||
                    status == "committed" || status == "pending" ||
                    status == "simulated_pending"

            if (isSuccess) {
                _error.value = null
                refreshBalanceAfterSend()
                true
            } else {
                val msg = result?.errorMessage ?: "Transaction failed (Status: ${result?.status})"
                _error.value = mapTransferError(msg)
                false
            }
        } catch (_: ZkLoginTxSigner.SessionExpiredException) {
            _error.value = "Google session expired — open Login and sign in with Google again, then retry the transfer."
            false
        } catch (_: ZkLoginTxSigner.SessionIncompleteException) {
            _error.value = "Google session file is from an old app version — sign in with Google again."
            false
        } catch (e: Exception) {
            _error.value = mapTransferError(e.message ?: "Unknown error")
            false
        }
    }

    /**
     * Registers the Google zkLogin wallet (no private key stored; signing
     * runs from the on-device session file) and switches to it.
     */
    suspend fun addZkLoginWallet(session: ZkLoginAuth.Session): WalletRecord {
        return walletMutationMutex.withLock {
            val record = WalletRecord(
                id = "zklogin-${session.address}",
                name = "Google zkLogin",
                address = session.address,
                curveType = "ZkLogin",
                privateKeyEncrypted = null,
                mnemonicEncrypted = null,
            )
            val persisted = try {
                walletStorage.loadWallets()
            } catch (_: Exception) {
                emptyList()
            }
            val current = (persisted + _wallets.value).distinctBy { it.id }
            val updated = if (current.any { it.id == record.id }) {
                current
            } else {
                current + record
            }
            try {
                walletStorage.saveWallets(updated)
            } catch (e: Exception) {
                android.util.Log.e("WalletViewModel", "Failed to save wallet record", e)
            }
            _wallets.value = updated
            _activeWallet.value = record
            prefs.edit { putString(KEY_ACTIVE_WALLET_ID, record.id) }
            refreshBalance()
            record
        }
    }

    internal fun mapTransferError(raw: String): String {
        val text = raw.lowercase(java.util.Locale.US)
        return when {
            text.contains("unexpected call_error") || text.contains("call_error") ->
                "Transfer failed: Local crypto error (Unexpected CALL_ERROR). This was a bug in BCS signing that is now fixed. Please retry. If it persists, re-import wallet and ensure curve type is correct."

            text.contains("invalid transaction signature") || text.contains("invalid_transaction_signature") ->
                "Transfer failed: the network rejected this transaction's signature. This is not a problem with your funds - it usually means the node runs older software than this app (its transaction hash differs from the one you signed), or this wallet's stored key no longer matches its address. Retry once; if it persists, check the node version or re-import the wallet with its recovery phrase."

            text.contains("requires two distinct") || text.contains("native_transfer_policy_not_satisfied") ||
                    text.contains("allows_single_coin_for_transfer_and_gas") ->
                "Native KANARI transfer needs enough balance to cover both the amount and gas. Reduce the amount or fund this wallet."

            text.contains("no single coin") && text.contains("can cover requested amount") -> {
                val coinType = Regex("""no single coin<([^>]+)>""", RegexOption.IGNORE_CASE)
                    .find(raw)?.groupValues?.getOrNull(1)
                val symbol = coinType?.substringAfterLast("::") ?: "token"
                if (symbol.equals("kanari", ignoreCase = true)) {
                    "Native KANARI transfer needs one Coin<KANARI> with enough balance to cover amount. Try a smaller amount or fund another coin."
                } else {
                    "No single $symbol coin can cover this amount. The app tried to consolidate the wallet's coins; check the available balance or try a smaller amount."
                }
            }

            text.contains("insufficient coin<") && text.contains("balance for consolidation") -> {
                val coinType = Regex("""insufficient coin<([^>]+)>""", RegexOption.IGNORE_CASE)
                    .find(raw)?.groupValues?.getOrNull(1)
                val symbol = coinType?.substringAfterLast("::") ?: "token"
                "Insufficient $symbol balance to send this amount. Check the available balance or try a smaller amount."
            }

            text.contains("no spendable native gas coin") ->
                "Insufficient gas coin. Need a separate Coin<KANARI> with enough Mist to pay gas (gas_limit * gas_price)."

            text.contains("out_of_gas") || text.contains("execution limit exceeded") ->
                "Transaction ran out of execution gas. Rebuild the app to pick up higher gas limits for token/NFT transfers (100,000) and escrow creation (1,000,000); paste the tx hash if it still fails."

            text.contains("krc_1155") && (text.contains("sub_status: some(2)") ||
                    text.contains("e_insufficient_balance")) ->
                "Transfer failed: the KRC-1155 balance object holds less than the amount requested. Refresh balances and send a smaller amount."

            text.contains("insufficient krc-1155 balance") ->
                "Transfer failed: this wallet's KRC-1155 balance is below the requested amount. Send a smaller amount."

            text.contains("no krc-1155 balance object found") ->
                "Transfer failed: this wallet holds no KRC-1155 balance for that token."

            text.contains("can be spent in one transaction") ->
                "Transfer failed: the amount is spread over too many balance objects. Send a smaller amount or consolidate first."

            text.contains("stack_trace") || text.contains("exec_state") || text.contains("vmerror") ->
                "Transaction failed during on-chain execution. Check the transaction details or contact support."

            raw.startsWith("Transfer failed:") -> raw
            else -> "Transfer failed: $raw"
        }
    }

    private fun sameAccountAddress(left: String, right: String): Boolean {
        fun canonical(value: String): String? {
            val hex = value.trim().removePrefix("0x").removePrefix("0X")
            if (hex.isEmpty() || hex.any { it.digitToIntOrNull(16) == null }) return null
            return hex.lowercase(java.util.Locale.US).padStart(64, '0')
        }
        return canonical(left) != null && canonical(left) == canonical(right)
    }
}
