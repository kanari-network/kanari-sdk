package com.jamesatomc.kanariapp.network.models

private val defaultDeepbookDeployment = DeepbookDeployment(
    packageId = "0x3ba63b92aac5f2bff87e580e820b61faf1c5fe9ae12f0bc8addd931a340b3146",
    registryId = "0x34f0a788bb281fee00cb4c2b7eb54d563293b1b96d7adeea1e80678196ce7c81",
    nativeTokenType = "0x2::kanari::KANARI",
    // The published DeepBook package on these networks has the numeric
    // trade arguments in quantity/price order, even though newer source uses
    // price/quantity. Keep this tied to the deployed package ABI.
    tradeArgumentOrder = DeepbookTradeArgumentOrder.QUANTITY_THEN_PRICE,
    pairs = listOf(
        DeepbookPairConfig("0x2::kanari::KANARI", "0x2::usd::USD", 9, 6),
    )
)

private val defaultEscrowDeployment = EscrowDeployment(
    packageId = "0x3ba63b92aac5f2bff87e580e820b61faf1c5fe9ae12f0bc8addd931a340b3146"
)

enum class KanariEnvironment(
    val url: String,
    val authUrl: String,
    val deepbook: DeepbookDeployment,
    val escrow: EscrowDeployment
) {
    local("http://10.0.2.2:6767/", "http://10.0.2.2:3000/", defaultDeepbookDeployment, defaultEscrowDeployment),
    dev("http://192.168.1.100:19001/", "http://10.0.2.2:3000/", defaultDeepbookDeployment, defaultEscrowDeployment);

    val baseUrl: String get() = url
}

data class DeepbookPairConfig(
    val baseType: String,
    val quoteType: String,
    val baseDecimals: Int,
    val quoteDecimals: Int
)

data class DeepbookDeployment(
    val packageId: String,
    val registryId: String,
    val nativeTokenType: String,
    val tradeArgumentOrder: DeepbookTradeArgumentOrder,
    val pairs: List<DeepbookPairConfig>
)

data class EscrowDeployment(
    val packageId: String
)

enum class DeepbookTradeArgumentOrder {
    PRICE_THEN_QUANTITY,
    QUANTITY_THEN_PRICE
}
