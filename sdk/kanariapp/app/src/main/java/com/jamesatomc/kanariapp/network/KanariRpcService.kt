package com.jamesatomc.kanariapp.network

import com.jamesatomc.kanariapp.network.models.*
import kotlinx.serialization.json.JsonElement
import retrofit2.http.Body
import retrofit2.http.POST

interface KanariRpcService {
    @POST("rpc")
    suspend fun call(@Body request: RpcRequest): RpcResponse<JsonElement>

    // Specific helpers for common types
    @POST("rpc")
    suspend fun getAccount(@Body request: RpcRequest): RpcResponse<AccountInfo>

    @POST("rpc")
    suspend fun getObjects(@Body request: RpcRequest): RpcResponse<OwnedObjectsResponse>

    @POST("rpc")
    suspend fun getTransaction(@Body request: RpcRequest): RpcResponse<TransactionDetails>

    @POST("rpc")
    suspend fun buildNativeTransfer(@Body request: RpcRequest): RpcResponse<ObjectTransferData>

    @POST("rpc")
    suspend fun submitObjectTransfer(@Body request: RpcRequest): RpcResponse<TransactionResult>

    @POST("rpc")
    suspend fun buildTokenTransfer(@Body request: RpcRequest): RpcResponse<CallFunctionData>

    @POST("rpc")
    suspend fun callFunction(@Body request: RpcRequest): RpcResponse<TransactionResult>

    @POST("rpc")
    suspend fun getAllBalances(@Body request: RpcRequest): RpcResponse<JsonElement>

    @POST("rpc")
    suspend fun getAllTransactions(@Body request: RpcRequest): RpcResponse<List<TransactionDetails>>

    @POST("rpc")
    suspend fun getOwnedNfts(@Body request: RpcRequest): RpcResponse<List<OwnedNft>>

    @POST("rpc")
    suspend fun getOwnedKrc1155Balances(@Body request: RpcRequest): RpcResponse<List<OwnedKrc1155Balance>>

    @POST("rpc")
    suspend fun getOwnedObjects(@Body request: RpcRequest): RpcResponse<OwnedObjectsResponse>

    @POST("rpc")
    suspend fun getSingleObject(@Body request: RpcRequest): RpcResponse<ObjectInfo>

    @POST("rpc")
    suspend fun getObjectsByType(@Body request: RpcRequest): RpcResponse<OwnedObjectsResponse>

    @POST("rpc")
    suspend fun buildNftTransfer(@Body request: RpcRequest): RpcResponse<CallFunctionData>

    @POST("rpc")
    suspend fun buildKrc1155Transfer(@Body request: RpcRequest): RpcResponse<CallFunctionData>

    // Generic call function builder for modules like DeepBook
    @POST("rpc")
    suspend fun buildCallFunction(@Body request: RpcRequest): RpcResponse<CallFunctionData>

    @POST("rpc")
    suspend fun buildProgrammableTransaction(
        @Body request: RpcRequest,
    ): RpcResponse<ProgrammableTransactionData>

    @POST("rpc")
    suspend fun submitProgrammableTransaction(
        @Body request: RpcRequest,
    ): RpcResponse<TransactionResult>

    @POST("rpc")
    suspend fun dryRunProgrammableTransaction(
        @Body request: RpcRequest,
    ): RpcResponse<TransactionResult>
}