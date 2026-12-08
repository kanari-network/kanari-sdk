package com.jamesatomc.kanariapp.network.models

private val defaultDeepbookDeployment = DeepbookDeployment(
    packageId = "0x3ba63b92aac5f2bff87e580e820b61faf1c5fe9ae12f0bc8addd931a340b3146",
    registryId = "0x967fb8557a5ca65cd1ee4d9057ded6a5e1f1bb7ce363608ec1c2e86146d10d0e",
    nativeTokenType = "0x2::kanari::KANARI",
    // Must match the place_bid/place_ask parameter order in deepbook.move.
    tradeArgumentOrder = DeepbookTradeArgumentOrder.PRICE_THEN_QUANTITY,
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
