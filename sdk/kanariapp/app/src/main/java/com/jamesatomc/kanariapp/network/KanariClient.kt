package com.jamesatomc.kanariapp.network

import android.util.Log
import com.jamesatomc.kanariapp.network.models.*
import com.jamesatomc.kanariapp.wallet.KanariWallet
import com.kanari.kanari_crypto.KanariCrypto
import kotlinx.coroutines.delay
import retrofit2.converter.kotlinx.serialization.asConverterFactory
import kotlinx.serialization.json.*
import okhttp3.MediaType.Companion.toMediaType
import okhttp3.OkHttpClient
import okhttp3.logging.HttpLoggingInterceptor
import retrofit2.Retrofit
import java.io.ByteArrayOutputStream
import java.nio.ByteBuffer
import java.nio.ByteOrder

class KanariClient(private val environment: KanariEnvironment) {
    private val json = Json {
        ignoreUnknownKeys = true
        coerceInputValues = true
        encodeDefaults = true
    }

    private val okHttpClient: OkHttpClient? by lazy {
        try {
            OkHttpClient.Builder()
                .addInterceptor(HttpLoggingInterceptor().apply {
                    level = HttpLoggingInterceptor.Level.BODY
                })
                .build()
        } catch (_: Throwable) {
            null
        }
    }

    val authService: AuthService by lazy {
        try {
            val builder = Retrofit.Builder()
                .baseUrl(environment.authUrl)
                .addConverterFactory(json.asConverterFactory("application/json".toMediaType()))
            okHttpClient?.let { builder.client(it) }
            builder.build().create(AuthService::class.java)
        } catch (_: Throwable) {
            java.lang.reflect.Proxy.newProxyInstance(
                AuthService::class.java.classLoader,
                arrayOf(AuthService::class.java)
            ) { _, _, _ -> null } as AuthService
        }
    }

    val rpcService: KanariRpcService by lazy {
        try {
            val builder = Retrofit.Builder()
                .baseUrl(environment.baseUrl)
                .addConverterFactory(json.asConverterFactory("application/json".toMediaType()))
            okHttpClient?.let { builder.client(it) }
            builder.build().create(KanariRpcService::class.java)
        } catch (_: Throwable) {
            java.lang.reflect.Proxy.newProxyInstance(
                KanariRpcService::class.java.classLoader,
                arrayOf(KanariRpcService::class.java)
            ) { _, _, _ -> null } as KanariRpcService
        }
    }

    // Auth Helper Methods
    suspend fun login(email: String, password: String): ApiResponse<LoginResponse>? {
        return try {
            val response = authService.login(LoginRequest(email, password))
            if (response.isSuccessful) response.body()
            else ApiResponse(false, error = response.errorBody()?.string() ?: "Login failed")
        } catch (e: Exception) {
            ApiResponse(false, error = e.message)
        }
    }

    private inline fun <reified T> RpcResponse<T>.orThrow(): T? {
        if (error != null) throw Exception(error!!.message)
        return result
    }

    private fun <T> RpcResponse<T>.orEmptyOnNotFound(emptyValue: T): T {
        if (error != null) {
            if (error!!.message.contains("Owner not found", ignoreCase = true)) return emptyValue
            throw Exception(error!!.message)
        }
        return result ?: emptyValue
    }

    // RPC Helper Methods
    suspend fun getAccount(address: String): AccountInfo? {
        val request = RpcRequest(
            method = "kanari_getOwner",
            params = JsonPrimitive(normalizeAddress(address))
        )
        val response = rpcService.getAccount(request)
        if (response.error != null) {
            if (response.error.message.contains("Owner not found", ignoreCase = true)) return null
            throw Exception(response.error.message)
        }
        return response.result
    }

    suspend fun getAllBalances(address: String): List<TokenBalance> {
        val request = RpcRequest(
            method = "kanari_getOwnerBalances",
            params = buildJsonObject { put("owner", normalizeAddress(address)) }
        )
        val balances: JsonElement = rpcService.getAllBalances(request).orEmptyOnNotFound(JsonArray(emptyList()))
        val list = mutableListOf<TokenBalance>()

        if (balances is JsonObject) {
            val rawBalances = balances["balances"] ?: balances["token_balances"]
            if (rawBalances is JsonArray) {
                rawBalances.forEach {
                    list.add(json.decodeFromJsonElement<TokenBalance>(it))
                }
            } else if (rawBalances is JsonObject) {
                rawBalances.forEach { (key, value) ->
                    val amount = value.jsonPrimitive.longOrNull ?: 0L
                    list.add(TokenBalance(tokenType = key, amount = amount, symbol = key.split("::").last()))
                }
            }
        }
        return list
    }

    suspend fun getAllTransactions(address: String, limit: Int = 50): List<TransactionDetails> {
        val request = RpcRequest(
            method = "kanari_getAllTransactions",
            params = buildJsonObject {
                put("owner", normalizeAddress(address))
                put("limit", limit)
            }
        )
        return rpcService.getAllTransactions(request).orEmptyOnNotFound(emptyList())
    }

    /** KRC-1155 balances owned by `address` (`kanari_getOwnedKrc1155Balances`). */
    suspend fun getOwnedKrc1155Balances(address: String): List<OwnedKrc1155Balance> {
        val request = RpcRequest(
            method = "kanari_getOwnedKrc1155Balances",
            params = buildJsonObject {
                put("owner", normalizeAddress(address))
            }
        )
        return rpcService.getOwnedKrc1155Balances(request)
            .orEmptyOnNotFound(emptyList())
    }

    suspend fun getOwnedNfts(address: String): List<OwnedNft> {
        val request = RpcRequest(
            method = "kanari_getOwnedNfts",
            params = buildJsonObject {
                put("owner", normalizeAddress(address))
            }
        )
        return rpcService.getOwnedNfts(request)
            .orEmptyOnNotFound(emptyList())
            .map { it.withLocalParse() }
    }

    /**
     * Fetch a single object by id (`kanari_getObject`), including its current
     * version and digest - required inputs for `*_ref` view functions.
     */
    suspend fun getObject(objectId: String): ObjectInfo {
        val request = RpcRequest(
            method = "kanari_getObject",
            params = buildJsonObject {
                put("object_id", kotlinx.serialization.json.JsonPrimitive(normalizeAddress(objectId)))
            }
        )
        val response = rpcService.getSingleObject(request)
        if (response.error != null) throw Exception(response.error.message)
        return response.result ?: throw Exception("Object not found: $objectId")
    }

    /**
     * Query all objects matching an exact type string (`kanari_getObjectsByType`).
     * Use the fully-qualified type including generic parameters, e.g.
     * `0x3ba6...::deepbook::OrderBook<0x2::kanari::KANARI, 0x2::usd::USD>`.
     */
    suspend fun getObjectsByType(objectType: String): List<ObjectInfo> {
        val request = RpcRequest(
            method = "kanari_getObjectsByType",
            params = buildJsonObject {
                put("object_type", objectType)
            }
        )
        val response = rpcService.getObjectsByType(request)
        if (response.error != null) throw Exception(response.error.message)
        return response.result?.objects ?: emptyList()
    }

    /**
     * Build the NFT transfer: the server resolves the NFT object
     * input, gas payment, and canonical call. Object arguments are
     * resolved through `object_inputs` and must remain empty BCS slots.
     */
    suspend fun buildNftTransfer(
        sender: String,
        recipient: String,
        objectId: String,
        gas: GasSettings = DEFAULT_GAS_SETTINGS
    ): CallFunctionData? {
        val request = RpcRequest(
            method = "kanari_buildNftTransfer",
            params = buildJsonObject {
                put("sender", sender)
                put("recipient", normalizeAddress(recipient))
                put("object_id", normalizeAddress(objectId))
                putGasSettings(gas)
                put("execute_immediate", true)
            }
        )
        val response = rpcService.buildNftTransfer(request)
        if (response.error != null) throw Exception(response.error.message)
        return response.result
    }

    suspend fun buildKrc1155Transfer(
        sender: String,
        recipient: String,
        tokenType: String,
        amount: Long,
        gas: GasSettings = DEFAULT_GAS_SETTINGS
    ): CallFunctionData? {
        val request = RpcRequest(
            method = "kanari_buildKrc1155Transfer",
            params = buildJsonObject {
                put("sender", sender)
                put("recipient", normalizeAddress(recipient))
                put("token_type", normalizeAddress(tokenType))
                put("amount", amount)
                putGasSettings(gas)
                put("execute_immediate", true)
            }
        )
        val response = rpcService.buildKrc1155Transfer(request)
        if (response.error != null) throw Exception(response.error.message)
        return response.result
    }

    suspend fun buildNativeTransfer(
        sender: String,
        recipient: String,
        amount: ULong,
        gas: GasSettings = DEFAULT_GAS_SETTINGS
    ): ObjectTransferData? {
        val request = RpcRequest(
            method = "kanari_buildNativeTransfer",
            params = buildJsonObject {
                put("sender", sender)
                put("recipient", normalizeAddress(recipient))
                put("amount", amount.toLong())
                putGasSettings(gas)
                put("execute_immediate", true)
            }
        )
        val response = rpcService.buildNativeTransfer(request)
        if (response.error != null) throw Exception(response.error.message)
        return response.result
    }

    private suspend fun buildNativeCoinConsolidation(
        sender: String,
        requiredAmount: ULong,
    ): CallFunctionData {
        val request = RpcRequest(
            method = "kanari_buildNativeCoinConsolidation",
            params = buildJsonObject {
                put("sender", sender)
                put("required_amount", requiredAmount.toLong())
                putGasSettings()
                put("execute_immediate", true)
            }
        )
        val response = rpcService.call(request)
        if (response.error != null) throw Exception(response.error.message)
        return json.decodeFromJsonElement(
            response.result ?: throw Exception("Coin consolidation builder returned no transaction")
        )
    }

    private suspend fun buildCoinConsolidation(
        sender: String,
        tokenType: String,
        requiredAmount: ULong,
    ): CallFunctionData {
        val request = RpcRequest(
            method = "kanari_buildNativeCoinConsolidation",
            params = buildJsonObject {
                put("sender", sender)
                put("token_type", normalizeTokenType(tokenType))
                put("required_amount", requiredAmount.toLong())
                putGasSettings()
                put("execute_immediate", true)
            }
        )
        val response = rpcService.call(request)
        if (response.error != null) throw Exception(response.error.message)
        val prepared = json.decodeFromJsonElement<CallFunctionData>(
            response.result ?: throw Exception("Coin consolidation builder returned no transaction")
        )
        val normalizedTokenType = normalizeTokenType(tokenType)
        if (prepared.module != "pay" || prepared.function != "join_vec" ||
            prepared.typeArgs.singleOrNull() != normalizedTokenType
        ) {
            throw Exception(
                "RPC node does not support token coin consolidation. Update the node before retrying."
            )
        }
        return prepared
    }

    suspend fun buildTokenTransfer(
        sender: String,
        recipient: String,
        tokenType: String,
        amount: ULong,
        gas: GasSettings = DEFAULT_GAS_SETTINGS
    ): CallFunctionData? {
        val normalizedTokenType = normalizeTokenType(tokenType)
        val request = RpcRequest(
            method = "kanari_buildTokenTransfer",
            params = buildJsonObject {
                put("sender", sender)
                put("recipient", normalizeAddress(recipient))
                put("token_type", normalizedTokenType)
                put("amount", amount.toLong())
                putGasSettings(gas)
                put("execute_immediate", true)
            }
        )
        val response = rpcService.buildTokenTransfer(request)
        if (response.error != null) throw Exception(response.error.message)
        return response.result
    }

    suspend fun submitCallFunction(data: CallFunctionData): TransactionResult? {
        val request = RpcRequest(
            method = "kanari_callFunction",
            params = json.encodeToJsonElement(data)
        )
        val response = rpcService.callFunction(request)
        if (response.error != null) throw Exception(response.error.message)
        return response.result
    }

    suspend fun submitObjectTransfer(data: ObjectTransferData): TransactionResult? {
        val request = RpcRequest(
            method = "kanari_submitObjectTransfer",
            params = json.encodeToJsonElement(data)
        )
        val response = rpcService.submitObjectTransfer(request)
        if (response.error != null) throw Exception(response.error.message)
        return response.result
    }

    private data class NativePrepared(
        val normalized: ObjectTransferData,
        val hash: ByteArray,
    )

    internal data class TokenPrepared(
        val normalized: CallFunctionData,
        val hash: ByteArray,
    )

    /**
     * Build + normalize + BCS-encode + hash a native transfer (no signing).
     * Shared by key-pair wallets (Ed25519/etc.) and zkLogin (JWT bundle).
     */
    private suspend fun prepareNativeTransfer(
        sender: String,
        recipient: String,
        amount: ULong,
    ): NativePrepared {
        val prepared = buildNativeTransfer(sender, recipient, amount)
            ?: throw Exception("Failed to build transaction: RPC returned no data")

        val coinRef = prepared.coinObjectRef
            ?: throw Exception("Transaction building failed: No Coin<KANARI> object can cover the transfer amount and gas. Reduce the amount or fund this wallet.")

        val normalizedRecipient = normalizeAddress(prepared.recipient)
        val normalizedCoinObjectId = normalizeAddress(coinRef.objectId)

        // Use gasPayment as returned by server, normalizing only object_ids to 32-byte form.
        val gasPayment = prepared.gasPayment
            ?: throw Exception("Prepared transaction missing gas_payment. Insufficient gas coin?")

        val normalizedGasPayment = gasPayment.copy(
            paymentObjects = gasPayment.paymentObjects.map { it.copy(objectId = normalizeAddress(it.objectId)) }
        )

        // Build BCS bytes manually to guarantee exact match with Rust `Transaction::hash()` (bcs::to_bytes + blake3)
        // Rust Transaction enum index: 0 PublishModule, 1 PublishPackage, 2 UpgradeModule, 3 UpgradePackage, 4 ExecuteFunction
        val txBytes = bcsEncodeNativeTransfer(
            sender = prepared.sender,
            coinObjectId = normalizedCoinObjectId,
            coinRef = coinRef.copy(objectId = normalizedCoinObjectId),
            recipient = normalizedRecipient,
            amount = prepared.amount,
            gasPayment = normalizedGasPayment,
            gasLimit = prepared.gasLimit,
            gasPrice = prepared.gasPrice
        )

        // Prefer the server's canonical hash: it is computed from the exact
        // Transaction that submitObjectTransfer reconstructs. Keep the local
        // encoder as a compatibility fallback for older nodes.
        val hash = prepared.transactionHash?.map { (it and 0xFF).toByte() }?.toByteArray()
            ?.takeIf { it.size == 32 }
            ?: KanariCrypto.blake3Hash(txBytes)

        val normalized = prepared.copy(
            // Ensure we send the normalized IDs that were signed
            coinObjectId = normalizedCoinObjectId,
            recipient = normalizedRecipient,
            gasPayment = normalizedGasPayment
        )
        return NativePrepared(normalized, hash)
    }

    private suspend fun prepareNativeTransferWithConsolidation(
        sender: String,
        recipient: String,
        amount: ULong,
        sign: suspend (ByteArray) -> ByteArray,
    ): NativePrepared {
        repeat(32) {
            try {
                return prepareNativeTransfer(sender, recipient, amount)
            } catch (e: Exception) {
                val message = e.message.orEmpty()
                if (!message.contains("No single Coin<", ignoreCase = true) ||
                    !message.contains("can cover requested amount", ignoreCase = true)
                ) throw e
            }

            val prepared = prepareCallTx(buildNativeCoinConsolidation(sender, amount))
            val signature = sign(prepared.hash)
            try {
                val result = submitCallFunction(
                    prepared.normalized.copy(signature = signature.map { it.toInt() and 0xFF })
                ) ?: throw Exception("Coin consolidation returned no transaction result")
                if (!result.success && !result.committed) {
                    throw Exception(result.errorMessage ?: "Coin consolidation transaction failed")
                }
            } catch (e: Exception) {
                val message = e.message.orEmpty()
                if (message.contains("object version mismatch", ignoreCase = true) ||
                    message.contains("object_version_mismatch", ignoreCase = true)
                ) {
                    delay(500L)
                    return@repeat
                }
                throw e
            }
        }
        throw Exception("Could not consolidate native coins enough to cover the requested transfer")
    }

    /**
     * Build + normalize + BCS-encode + hash a token transfer (no signing).
     * Shared by key-pair wallets and zkLogin.
     */
    private suspend fun prepareTokenTransfer(
        sender: String,
        recipient: String,
        tokenType: String,
        amount: ULong,
    ): TokenPrepared {
        val prepared = buildTokenTransfer(sender, recipient, tokenType, amount)
            ?: throw Exception("Failed to build token transfer: RPC returned no data")
        return prepareCallTx(prepared)
    }

    private suspend fun prepareTokenTransferWithConsolidation(
        sender: String,
        recipient: String,
        tokenType: String,
        amount: ULong,
        sign: suspend (ByteArray) -> ByteArray,
    ): TokenPrepared {
        repeat(32) {
            try {
                return prepareTokenTransfer(sender, recipient, tokenType, amount)
            } catch (e: Exception) {
                val message = e.message.orEmpty()
                if (!message.contains("No single Coin<", ignoreCase = true) ||
                    !message.contains("can cover requested amount", ignoreCase = true)
                ) throw e
            }

            val prepared = prepareCallTx(buildCoinConsolidation(sender, tokenType, amount))
            val signature = sign(prepared.hash)
            try {
                val result = submitCallFunction(
                    prepared.normalized.copy(signature = signature.map { it.toInt() and 0xFF })
                ) ?: throw Exception("Coin consolidation returned no transaction result")
                if (!result.success && !result.committed) {
                    throw Exception(result.errorMessage ?: "Coin consolidation transaction failed")
                }
            } catch (e: Exception) {
                val message = e.message.orEmpty()
                if (message.contains("object version mismatch", ignoreCase = true) ||
                    message.contains("object_version_mismatch", ignoreCase = true)
                ) {
                    delay(500L)
                    return@repeat
                }
                throw e
            }
        }
        throw Exception("Could not consolidate token coins enough to cover the requested transfer")
    }

    /**
     * Normalize + BCS-encode + hash any server-prepared call
     * (`ExecuteFunction`) that is not yet signed. Works for both token
     * transfers and NFT transfers (`0x2::transfer::transfer<T>`).
     */
    internal fun prepareCallTx(
        prepared: CallFunctionData,
    ): TokenPrepared {
        // Normalize gas payment objectIds for signing consistency
        val normalizedGasPayment = prepared.gasPayment?.let { gp ->
            gp.copy(paymentObjects = gp.paymentObjects.map { it.copy(objectId = normalizeAddress(it.objectId)) })
        }

        val normalizedObjectInputs = prepared.objectInputs?.map { input ->
            input.copy(objectRef = input.objectRef.copy(objectId = normalizeAddress(input.objectRef.objectId)))
        } ?: emptyList()

        // Convert args from List<List<Int>> to List<ByteArray>
        val argsBytes = prepared.args.map { list -> list.map { (it and 0xFF).toByte() }.toByteArray() }

        // Module is "package::module" e.g. "0xabc::usdt"
        val fullModule = "${prepared.packageAddr}::${prepared.module}"

        val txBytes = bcsEncodeExecuteFunction(
            sender = prepared.sender,
            module = fullModule,
            function = prepared.function,
            typeArgs = prepared.typeArgs,
            args = argsBytes,
            objectInputs = normalizedObjectInputs,
            gasPayment = normalizedGasPayment,
            gasLimit = prepared.gasLimit,
            gasPrice = prepared.gasPrice
        )

        val hash = KanariCrypto.blake3Hash(txBytes)

        val normalized = prepared.copy(
            // Normalize object inputs/gas payment that were signed
            objectInputs = if (normalizedObjectInputs.isEmpty()) null else normalizedObjectInputs,
            gasPayment = normalizedGasPayment
        )
        return TokenPrepared(normalized, hash)
    }

    suspend fun transfer(
        wallet: KanariWallet,
        recipient: String,
        amount: ULong
    ): TransactionResult? {
        val p = prepareNativeTransferWithConsolidation(wallet.taggedAddress, recipient, amount) {
            wallet.sign(it)
        }

        // Sign the hash with the wallet's curve
        val signature = wallet.sign(p.hash)

        // Local verify is best-effort only - swallow CALL_ERROR to avoid masking real RPC error.
        // Previous implementation passed taggedAddress as raw hex which caused `Unexpected CALL_ERROR`.
        try {
            val isLocalValid = KanariCrypto.verifySignature(wallet.taggedAddress, p.hash, signature, wallet.curveType)
            Log.d("KanariClient", "Local signature verification: $isLocalValid")
            // Don't throw on false - let server be the source of truth; just log.
            if (!isLocalValid) {
                Log.w(
                    "KanariClient",
                    "Local signature verification returned false - proceeding anyway, server will validate"
                )
            }
        } catch (e: Exception) {
            Log.w("KanariClient", "Local signature verification threw (ignored): ${e.message}")
            // Do not throw - this was the source of `Unexpected CALL_ERROR` in UI.
        }

        return submitObjectTransfer(
            p.normalized.copy(signature = signature.map { it.toInt() and 0xFF })
        )
    }

    suspend fun transferToken(
        wallet: KanariWallet,
        recipient: String,
        tokenType: String,
        amount: ULong
    ): TransactionResult? {
        val p = prepareTokenTransferWithConsolidation(
            wallet.taggedAddress,
            recipient,
            tokenType,
            amount,
        ) { wallet.sign(it) }

        val signature = wallet.sign(p.hash)

        try {
            val ok = KanariCrypto.verifySignature(wallet.taggedAddress, p.hash, signature, wallet.curveType)
            Log.d("KanariClient", "Token transfer local verify: $ok")
        } catch (e: Exception) {
            Log.w("KanariClient", "Token local verify ignored: ${e.message}")
        }

        return submitCallFunction(p.normalized.copy(signature = signature.map { it.toInt() and 0xFF }))
    }

    /**
     * zkLogin native transfer. The sender is the raw derived address as
     * `ZkLogin:<address>` and the transaction hash is signed with the
     * session's ephemeral Ed25519 key; the resulting JWT bundle becomes the
     * opaque `signature` the chain re-verifies. Throws
     * [ZkLoginTxSigner.SessionExpiredException] when the Google id_token is
     * too old — the caller should route the user back through sign-in.
     */
    suspend fun transferZkLogin(
        session: com.jamesatomc.kanariapp.wallet.zklogin.ZkLoginAuth.Session,
        recipient: String,
        amount: ULong,
    ): TransactionResult? {
        val p = prepareNativeTransferWithConsolidation(
            "ZkLogin:${session.address}",
            recipient,
            amount,
        ) { hash ->
            com.jamesatomc.kanariapp.wallet.zklogin.ZkLoginTxSigner
                .sign(session, hash, System.currentTimeMillis() / 1000)
        }
        val signature = com.jamesatomc.kanariapp.wallet.zklogin.ZkLoginTxSigner
            .sign(session, p.hash, System.currentTimeMillis() / 1000)
        Log.d("KanariClient", "zkLogin bundle bytes: ${signature.size}")
        return submitObjectTransfer(
            p.normalized.copy(signature = signature.map { it.toInt() and 0xFF })
        )
    }

    suspend fun transferTokenZkLogin(
        session: com.jamesatomc.kanariapp.wallet.zklogin.ZkLoginAuth.Session,
        recipient: String,
        tokenType: String,
        amount: ULong,
    ): TransactionResult? {
        val p = prepareTokenTransferWithConsolidation(
            "ZkLogin:${session.address}",
            recipient,
            tokenType,
            amount,
        ) { hash ->
            com.jamesatomc.kanariapp.wallet.zklogin.ZkLoginTxSigner
                .sign(session, hash, System.currentTimeMillis() / 1000)
        }
        val signature = com.jamesatomc.kanariapp.wallet.zklogin.ZkLoginTxSigner
            .sign(session, p.hash, System.currentTimeMillis() / 1000)
        return submitCallFunction(
            p.normalized.copy(signature = signature.map { it.toInt() and 0xFF })
        )
    }

    /**
     * Send an NFT owned by `wallet` to `recipient`, signing the prepared
     * `0x2::transfer::transfer<T>` entry call with the wallet key.
     */
    suspend fun transferNft(
        wallet: KanariWallet,
        recipient: String,
        objectId: String,
    ): TransactionResult? {
        // Query and validate owned objects with the wallet's canonical
        // account address. Keep the curve-tagged sender in the signed
        // transaction so hybrid signature verification still identifies
        // the correct key type.
        val prepared = buildNftTransfer(wallet.address, recipient, objectId)
            ?: throw Exception("Failed to build NFT transfer: RPC returned no data")
        val p = prepareCallTx(prepared.copy(sender = wallet.taggedAddress))

        val signature = wallet.sign(p.hash)

        try {
            KanariCrypto.verifySignature(wallet.taggedAddress, p.hash, signature, wallet.curveType)
        } catch (e: Exception) {
            Log.w("KanariClient", "NFT local verify ignored: ${e.message}")
        }

        return submitCallFunction(p.normalized.copy(signature = signature.map { it.toInt() and 0xFF }))
    }

    /** zkLogin flavor of [transferNft]: signs with the on-device session. */
    suspend fun transferNftZkLogin(
        session: com.jamesatomc.kanariapp.wallet.zklogin.ZkLoginAuth.Session,
        recipient: String,
        objectId: String,
    ): TransactionResult? {
        val p = prepareCallTx(
            buildNftTransfer("ZkLogin:${session.address}", recipient, objectId)
                ?: throw Exception("Failed to build NFT transfer: RPC returned no data")
        )
        val signature = com.jamesatomc.kanariapp.wallet.zklogin.ZkLoginTxSigner
            .sign(session, p.hash, System.currentTimeMillis() / 1000)
        return submitCallFunction(
            p.normalized.copy(signature = signature.map { it.toInt() and 0xFF })
        )
    }

    suspend fun transferKrc1155(
        wallet: KanariWallet,
        recipient: String,
        tokenType: String,
        amount: Long,
    ): TransactionResult? {
        val prepared = buildKrc1155Transfer(wallet.address, recipient, tokenType, amount)
            ?: throw Exception("Failed to build KRC-1155 transfer: RPC returned no data")
        val p = prepareCallTx(prepared.copy(sender = wallet.taggedAddress))

        val signature = wallet.sign(p.hash)

        try {
            KanariCrypto.verifySignature(wallet.taggedAddress, p.hash, signature, wallet.curveType)
        } catch (e: Exception) {
            Log.w("KanariClient", "KRC-1155 local verify ignored: ${e.message}")
        }

        return submitCallFunction(p.normalized.copy(signature = signature.map { it.toInt() and 0xFF }))
    }

    /** zkLogin flavor of [transferKrc1155]. */
    suspend fun transferKrc1155ZkLogin(
        session: com.jamesatomc.kanariapp.wallet.zklogin.ZkLoginAuth.Session,
        recipient: String,
        tokenType: String,
        amount: Long,
    ): TransactionResult? {
        val p = prepareCallTx(
            buildKrc1155Transfer("ZkLogin:${session.address}", recipient, tokenType, amount)
                ?: throw Exception("Failed to build KRC-1155 transfer: RPC returned no data")
        )
        val signature = com.jamesatomc.kanariapp.wallet.zklogin.ZkLoginTxSigner
            .sign(session, p.hash, System.currentTimeMillis() / 1000)
        return submitCallFunction(
            p.normalized.copy(signature = signature.map { it.toInt() and 0xFF })
        )
    }


    // ==================== BCS Manual Encoding (matches Rust bcs::to_bytes) ====================

    private fun bcsEncodeNativeTransfer(
        sender: String,
        coinObjectId: String,
        coinRef: ObjectRef,
        recipient: String,
        amount: ULong,
        gasPayment: GasPayment,
        gasLimit: ULong,
        gasPrice: ULong
    ): ByteArray =
        bcsEncodeExecuteFunction(
            sender,
            "0x2::kanari",
            "transfer",
            emptyList(),
            listOf(hexToBytes(coinObjectId), u64ToBytes(amount), hexToBytes(recipient)),
            listOf(ObjectInput(coinRef, ObjectOwnerKind.AddressOwner(sender), true)),
            gasPayment,
            gasLimit,
            gasPrice
        )

    private fun bcsEncodeExecuteFunction(
        sender: String,
        module: String,
        function: String,
        typeArgs: List<String>,
        args: List<ByteArray>,
        objectInputs: List<ObjectInput>,
        gasPayment: GasPayment?,
        gasLimit: ULong,
        gasPrice: ULong
    ): ByteArray {
        val out = ByteArrayOutputStream()
        writeUleb128(out, 4) // ExecuteFunction variant
        writeString(out, sender)
        writeString(out, module)
        writeString(out, function)
        // type_args
        writeUleb128(out, typeArgs.size)
        for (ta in typeArgs) writeString(out, ta)
        // args
        writeUleb128(out, args.size)
        for (a in args) writeVectorU8(out, a)
        // object_inputs
        writeUleb128(out, objectInputs.size)
        for (inp in objectInputs) {
            writeObjectRef(out, inp.objectRef)
            if (inp.owner != null) {
                out.write(1)
                when (val o = inp.owner) {
                    is ObjectOwnerKind.AddressOwner -> {
                        writeUleb128(out, 0)
                        writeString(out, o.address)
                    }

                    ObjectOwnerKind.Shared -> writeUleb128(out, 1)
                    ObjectOwnerKind.Immutable -> writeUleb128(out, 2)
                }
            } else {
                out.write(0)
            }
            out.write(if (inp.mutable) 1 else 0)
        }
        // gas_payment option
        if (gasPayment != null) {
            out.write(1)
            writeGasPayment(out, gasPayment)
        } else {
            out.write(0)
        }
        writeU64(out, gasLimit)
        writeU64(out, gasPrice)
        return out.toByteArray()
    }

    fun normalizeTokenType(tokenType: String): String {
        val parts = tokenType.split("::")
        if (parts.size < 3) throw IllegalArgumentException("Invalid token type: $tokenType (expected address::module::struct)")
        var pkg = parts[0].trim()
        if (!pkg.startsWith("0x")) pkg = "0x$pkg"
        // Keep short addresses like 0x2 as-is, otherwise pad to 32 bytes for canonical form
        val hex = pkg.removePrefix("0x")
        val normalizedPkg = if (hex.length >= 64) {
            "0x${hex.lowercase().padStart(64, '0')}"
        } else {
            // short form is valid on-chain; keep lowercase without padding for RPC compatibility
            // but flutter's normalizeTokenType keeps short as-is
            "0x${hex.lowercase()}"
        }
        return "$normalizedPkg::${parts[1]}::${parts[2]}"
    }

    private fun writeObjectInput(out: ByteArrayOutputStream, coinRef: ObjectRef, sender: String) {
        writeObjectRef(out, coinRef)
        // owner: option<ObjectOwnerKind> Some(AddressOwner(sender)) -> 1 + (enum tag 0 + string)
        out.write(1)
        writeUleb128(out, 0) // AddressOwner
        writeString(out, sender)
        // mutable: bool true -> 1
        out.write(1)
    }

    private fun writeObjectRef(out: ByteArrayOutputStream, ref: ObjectRef) {
        writeString(out, ref.objectId)
        // version: option<u64>
        if (ref.version != null) {
            out.write(1)
            writeU64(out, ref.version)
        } else {
            out.write(0)
        }
        // digest: option<string>
        if (ref.digest != null) {
            out.write(1)
            writeString(out, ref.digest)
        } else {
            out.write(0)
        }
    }

    private fun writeGasPayment(out: ByteArrayOutputStream, gp: GasPayment) {
        // payment_objects: vector<ObjectRef>
        writeUleb128(out, gp.paymentObjects.size)
        for (obj in gp.paymentObjects) {
            writeObjectRef(out, obj)
        }
        writeString(out, gp.owner)
        writeU64(out, gp.budget)
        writeU64(out, gp.price)
        if (gp.coinType != null) {
            out.write(1)
            writeString(out, gp.coinType)
        } else {
            out.write(0)
        }
        if (gp.priceVersion != null) {
            out.write(1)
            writeU64(out, gp.priceVersion)
        } else {
            out.write(0)
        }
    }

    private fun writeString(out: ByteArrayOutputStream, s: String) {
        val bytes = s.toByteArray(Charsets.UTF_8)
        writeUleb128(out, bytes.size)
        out.write(bytes)
    }

    private fun writeU64(out: ByteArrayOutputStream, v: ULong) {
        val buf = ByteBuffer.allocate(8).order(ByteOrder.LITTLE_ENDIAN).putLong(v.toLong())
        out.write(buf.array())
    }

    private fun writeVectorU8(out: ByteArrayOutputStream, bytes: ByteArray) {
        writeUleb128(out, bytes.size)
        out.write(bytes)
    }

    private fun writeUleb128(out: ByteArrayOutputStream, value: Int) {
        var v = value.toLong() and 0xFFFFFFFFL
        while (true) {
            var byte = (v and 0x7FL).toInt()
            v = v ushr 7
            if (v != 0L) {
                byte = byte or 0x80
                out.write(byte)
            } else {
                out.write(byte)
                break
            }
        }
    }

    private fun writeUleb128(out: ByteArrayOutputStream, value: ULong) {
        var v = value
        while (true) {
            var byte = (v and 0x7FuL).toInt()
            v = v shr 7
            if (v != 0uL) {
                byte = byte or 0x80
                out.write(byte)
            } else {
                out.write(byte)
                break
            }
        }
    }

    internal fun hexToBytes(hex: String): ByteArray {
        val s = hex.removePrefix("0x")
        val clean = if (s.length % 2 != 0) "0$s" else s
        val data = ByteArray(clean.length / 2)
        for (i in 0 until clean.length step 2) {
            data[i / 2] = ((Character.digit(clean[i], 16) shl 4) + Character.digit(clean[i + 1], 16)).toByte()
        }
        return data
    }

    private fun u64ToBytes(value: ULong): ByteArray {
        val buffer = ByteBuffer.allocate(8).order(ByteOrder.LITTLE_ENDIAN)
        buffer.putLong(value.toLong())
        return buffer.array()
    }

    internal fun u64ToHex(value: ULong): String {
        val buffer = ByteBuffer.allocate(8).order(ByteOrder.LITTLE_ENDIAN)
        buffer.putLong(value.toLong())
        return "0x${buffer.array().joinToString("") { "%02x".format(it) }}"
    }

    internal fun normalizeAddress(address: String): String {
        // Do not normalize tagged addresses (contain ':') - they are Curve:hex strings.
        if (address.contains(":")) return address
        val clean = address.removePrefix("0x").lowercase()
        // If already hex with odd length, pad; then pad to 64 chars (32 bytes) for canonical addresses.
        // Short addresses like 0x2 stay short in some contexts but for transaction args we need 32-byte form.
        return "0x${clean.padStart(64, '0')}"
    }
}
