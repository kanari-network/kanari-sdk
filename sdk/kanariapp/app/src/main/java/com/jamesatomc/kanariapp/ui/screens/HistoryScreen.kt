package com.jamesatomc.kanariapp.ui.screens

import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.ContentCopy
import androidx.compose.material.icons.filled.History
import androidx.compose.material.icons.filled.NorthEast
import androidx.compose.material.icons.filled.Refresh
import androidx.compose.material.icons.filled.SouthWest
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.compose.ui.text.style.TextOverflow
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import com.jamesatomc.kanariapp.network.models.TransactionDetails
import com.jamesatomc.kanariapp.ui.components.DetailRowShared
import com.jamesatomc.kanariapp.ui.components.LoadingEmptyState
import com.jamesatomc.kanariapp.ui.components.copyToClipboard
import com.jamesatomc.kanariapp.ui.components.formatAmountExact
import com.jamesatomc.kanariapp.ui.components.formatAmountExactOrUnknown
import com.jamesatomc.kanariapp.wallet.WalletViewModel

/// Protocol constants matching the node's `settlement_token_decimals`
/// (KANARI = 9, USD = 6). Only used for gas-fee amounts, which are always
/// denominated in the settlement coin; arbitrary tokens never get a fallback.
private fun settlementDecimalsOrNull(coinType: String?): Int? {
    val normalized = coinType?.lowercase() ?: return null
    return when {
        normalized.endsWith("::usd::usd") -> 6
        normalized.endsWith("::kanari::kanari") -> 9
        else -> null
    }
}

private fun formatGasFee(tx: TransactionDetails, amount: Long): String {
    val coinType = tx.gasPayment?.coinType ?: "0x2::kanari::KANARI"
    val decimals = settlementDecimalsOrNull(coinType)
    val symbol = coinType.substringAfterLast("::").ifBlank { "KANARI" }
    val formattedAmount = decimals?.let { formatAmountExact(amount, it) }
        ?: "$amount (raw, decimals unknown; $coinType)"
    return "$formattedAmount $symbol"
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun HistoryScreen(viewModel: WalletViewModel) {
    val transactions by viewModel.transactions.collectAsStateWithLifecycle()
    val isLoading by viewModel.isLoading.collectAsStateWithLifecycle()
    val activeWallet by viewModel.activeWallet.collectAsStateWithLifecycle()
    val tokenBalances by viewModel.tokenBalances.collectAsStateWithLifecycle()
    // Same CoinMetadata the node indexed for the wallet's tokens; covers
    // transfers whose entry came back without transfer_decimals.
    val decimalsByType = remember(tokenBalances) {
        tokenBalances
            .mapNotNull { balance -> balance.decimals?.let { balance.tokenType.lowercase() to it } }
            .toMap()
    }
    var selectedTx by remember { mutableStateOf<TransactionDetails?>(null) }

    Scaffold(
        topBar = {
            TopAppBar(
                title = { Text("History", style = MaterialTheme.typography.titleLarge) },
                actions = {
                    IconButton(onClick = { viewModel.refreshBalance() }) {
                        Icon(Icons.Default.Refresh, contentDescription = "Refresh")
                    }
                }
            )
        }
    ) { padding ->
        LoadingEmptyState(
            isLoading = isLoading,
            items = transactions,
            emptyIcon = Icons.Default.History,
            emptyText = "No Transactions Yet",
            modifier = Modifier.padding(padding)
        ) {
            LazyColumn(
                modifier = Modifier.fillMaxSize(),
                contentPadding = PaddingValues(bottom = 110.dp) // Space for the floating NavigationBar
            ) {
                items(transactions, key = { it.hash }) { tx ->
                    HistoryItem(
                        tx,
                        tx.isIncomingTo(activeWallet?.address),
                        decimalsByType = decimalsByType,
                        onClick = { selectedTx = tx })
                }
            }
        }
    }

    selectedTx?.let { tx ->
        val isIncoming = tx.isIncomingTo(activeWallet?.address)
        ModalBottomSheet(onDismissRequest = { selectedTx = null }) {
            TransactionDetailSheet(
                tx = tx,
                isIncoming = isIncoming,
                decimalsByType = decimalsByType,
                onDismiss = { selectedTx = null })
        }
    }
}

private fun TransactionDetails.isIncomingTo(walletAddress: String?): Boolean {
    val myAdder = walletAddress?.lowercase() ?: return false
    return !(myAdder == sender.lowercase() || myAdder == senderAddress?.lowercase())
}

@Composable
fun HistoryItem(
    tx: TransactionDetails,
    isIncoming: Boolean,
    decimalsByType: Map<String, Int> = emptyMap(),
    onClick: () -> Unit
) {
    ListItem(
        headlineContent = {
            Text(
                tx.txType,
                fontWeight = FontWeight.SemiBold,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis
            )
        },
        supportingContent = {
            Text(
                if (isIncoming) "From: ${tx.sender.take(12)}..." else "Sent • ${tx.status}",
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
                style = MaterialTheme.typography.bodySmall
            )
        },
        leadingContent = {
            Surface(
                shape = androidx.compose.foundation.shape.CircleShape,
                color = (if (isIncoming) MaterialTheme.colorScheme.primary else MaterialTheme.colorScheme.error).copy(
                    alpha = 0.1f
                ),
                modifier = Modifier.size(40.dp)
            ) {
                Box(contentAlignment = Alignment.Center) {
                    Icon(
                        imageVector = if (isIncoming) Icons.Default.SouthWest else Icons.Default.NorthEast,
                        contentDescription = null,
                        tint = if (isIncoming) MaterialTheme.colorScheme.primary else MaterialTheme.colorScheme.error,
                        modifier = Modifier.size(20.dp)
                    )
                }
            }
        },
        trailingContent = {
            val firstTransfer = tx.transfers?.firstOrNull()
            val transferAmt = firstTransfer?.transferAmount
            // No transfer amount (CALL / fee-only tx): show the gas fee,
            // which is always denominated in the settlement coin.
            val showingGasFee = transferAmt == null
            val displayAmount =
                transferAmt?.toLong() ?: (tx.gasFee ?: tx.effects?.gasUsed ?: tx.gasUsed ?: 0L)
            val displayToken =
                if (showingGasFee) tx.gasPayment?.coinType ?: "0x2::kanari::KANARI"
                else firstTransfer?.transferTokenType
            // Decimals source order: transfer entry (on-chain CoinMetadata),
            // then the wallet's balance metadata for the same token, then
            // protocol constants for the settlement coin. Never invent
            // decimals for unknown tokens.
            val displayDecimals: Int? = if (showingGasFee) {
                settlementDecimalsOrNull(displayToken)
            } else {
                firstTransfer?.transferDecimals
                    ?: displayToken?.lowercase()?.let { decimalsByType[it] }
            }
            val tokenSymbol = displayToken?.split("::")?.lastOrNull() ?: "KANARI"
            val extraCount = (tx.transfers?.size ?: 0).let { if (it > 1) " (+${it - 1})" else "" }
            val sign = if (isIncoming && transferAmt != null) "+" else "-"

            Column(horizontalAlignment = Alignment.End) {
                Text(
                    text = "$sign${formatAmountExactOrUnknown(displayAmount, displayDecimals)}",
                    color = if (isIncoming) MaterialTheme.colorScheme.primary else if (transferAmt != null) MaterialTheme.colorScheme.onSurface else MaterialTheme.colorScheme.error,
                    style = MaterialTheme.typography.bodyMedium.copy(
                        fontFamily = FontFamily.Monospace,
                        fontWeight = FontWeight.Bold
                    ),
                    modifier = Modifier.padding(end = 12.dp)
                )
                Text(
                    text = "$tokenSymbol$extraCount",
                    style = MaterialTheme.typography.labelSmall.copy(fontSize = 10.sp),
                    color = MaterialTheme.colorScheme.onSurfaceVariant.copy(alpha = 0.7f),
                    modifier = Modifier.padding(end = 12.dp)
                )
            }
        },
        modifier = Modifier.clickable(onClick = onClick)
    )
}

@Composable
fun TransactionDetailSheet(
    tx: TransactionDetails,
    isIncoming: Boolean,
    decimalsByType: Map<String, Int> = emptyMap(),
    onDismiss: () -> Unit
) {
    val context = LocalContext.current
    Column(
        modifier = Modifier.fillMaxWidth().padding(16.dp).verticalScroll(rememberScrollState()).navigationBarsPadding(),
        verticalArrangement = Arrangement.spacedBy(12.dp)
    ) {
        Text("Transaction Details", style = MaterialTheme.typography.titleLarge, fontWeight = FontWeight.Bold)
        HorizontalDivider()
        DetailRowShared(label = "Type", value = tx.txType)
        DetailRowShared(
            label = "Status", value = tx.status, valueColor = when (tx.status.lowercase()) {
                "committed", "success" -> MaterialTheme.colorScheme.primary; "failed" -> MaterialTheme.colorScheme.error; else -> MaterialTheme.colorScheme.onSurface
            }
        )
        DetailRowShared(label = "Direction", value = if (isIncoming) "Incoming" else "Outgoing")

        val allDetailTransfers = tx.transfers.orEmpty()
        allDetailTransfers.forEachIndexed { index, detailTransfer ->
            val labelSuffix = if (allDetailTransfers.size > 1) " ${index + 1}" else ""
            detailTransfer.transferAmount?.let { amt ->
                val tokenType = detailTransfer.transferTokenType
                val symbol = tokenType?.split("::")?.lastOrNull() ?: "KANARI"
                val decimals = detailTransfer.transferDecimals
                    ?: tokenType?.lowercase()?.let { decimalsByType[it] }
                DetailRowShared(
                    label = "Transfer Amount$labelSuffix",
                    value = formatAmountExactOrUnknown(amt.toLong(), decimals) + " " + symbol
                )
            }
            detailTransfer.transferTokenType?.let { DetailRowShared(label = "Token Type$labelSuffix", value = it) }
            detailTransfer.recipient?.let { CopyableDetailRow(label = "Recipient$labelSuffix", value = it) }
        }

        CopyableDetailRow(label = "Hash", value = tx.hash)
        CopyableDetailRow(label = "Sender", value = tx.sender)
        tx.senderAddress?.let { CopyableDetailRow(label = "Sender Address", value = it) }
        tx.module?.let { DetailRowShared(label = "Module", value = it) }
        tx.function?.let { DetailRowShared(label = "Function", value = it) }
        DetailRowShared(label = "Gas Limit", value = tx.gasLimit.toString())
        DetailRowShared(label = "Gas Price", value = tx.gasPrice.toString())
        tx.gasFee?.let { DetailRowShared(label = "Gas Fee", value = formatGasFee(tx, it)) }
        tx.gasUsed?.let { DetailRowShared(label = "Gas Used", value = it.toString()) }
        tx.gasPayment?.let { gp ->
            DetailRowShared(label = "Gas Coin Type", value = gp.coinType ?: "0x2::kanari::KANARI")
            DetailRowShared(label = "Gas Budget", value = gp.budget.toString())
            DetailRowShared(label = "Gas Payment Price", value = gp.price.toString())
            gp.priceVersion?.let { DetailRowShared(label = "Gas Price Version", value = it.toString()) }
            DetailRowShared(label = "Gas Payment Owner", value = gp.owner)
            if (gp.paymentObjects.isNotEmpty()) {
                DetailRowShared(
                    label = "Gas Payment Objects",
                    value = gp.paymentObjects.joinToString(" | ") { ref ->
                        listOfNotNull(
                            ref.objectId,
                            ref.version?.let { v -> "v$v" },
                            ref.digest?.take(12)
                        ).joinToString(" · ")
                    }
                )
            }
        }
        tx.blockHeight?.let { DetailRowShared(label = "Block Height", value = it.toString()) }
        tx.effects?.let { eff ->
            DetailRowShared(label = "Effects Status", value = eff.status)
            DetailRowShared(label = "Effects Gas", value = eff.gasUsed.toString())
            if (eff.objectChanges.isNotEmpty()) {
                Text(
                    "Object Changes (${eff.objectChanges.size})",
                    style = MaterialTheme.typography.titleSmall,
                    fontWeight = FontWeight.Bold,
                    modifier = Modifier.padding(top = 8.dp)
                )
                eff.objectChanges.take(10).forEach { ch ->
                    Surface(
                        shape = MaterialTheme.shapes.small,
                        color = MaterialTheme.colorScheme.surfaceVariant.copy(alpha = 0.5f),
                        modifier = Modifier.fillMaxWidth()
                    ) {
                        Column(Modifier.padding(8.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) {
                            Text(ch.changeType, style = MaterialTheme.typography.labelMedium)
                            Text(
                                ch.objectRef.objectId,
                                style = MaterialTheme.typography.bodySmall.copy(fontFamily = FontFamily.Monospace),
                                maxLines = 1
                            )
                            ch.type?.let {
                                Text(
                                    it,
                                    style = MaterialTheme.typography.bodySmall,
                                    color = MaterialTheme.colorScheme.onSurfaceVariant
                                )
                            }
                        }
                    }
                }
            }
        }
        tx.moduleFunctions?.takeIf { it.isNotEmpty() }?.let { fns ->
            Text(
                "Functions",
                style = MaterialTheme.typography.titleSmall,
                fontWeight = FontWeight.Bold,
                modifier = Modifier.padding(top = 8.dp)
            )
            fns.take(10).forEach { Text("• $it", style = MaterialTheme.typography.bodySmall) }
        }
        Spacer(Modifier.height(8.dp))
        Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.spacedBy(12.dp)) {
            OutlinedButton(
                onClick = { copyToClipboard(context, tx.hash, toast = "Hash copied"); },
                modifier = Modifier.weight(1f)
            ) {
                Icon(Icons.Default.ContentCopy, contentDescription = null, modifier = Modifier.size(18.dp))
                Spacer(Modifier.width(8.dp)); Text("Copy Hash")
            }
            Button(onClick = onDismiss, modifier = Modifier.weight(1f)) { Text("Close") }
        }
        Spacer(Modifier.height(12.dp))
    }
}

@Composable
private fun CopyableDetailRow(label: String, value: String) {
    val context = LocalContext.current
    Column(Modifier.fillMaxWidth()) {
        Text(label, style = MaterialTheme.typography.labelMedium, color = MaterialTheme.colorScheme.onSurfaceVariant)
        Row(
            Modifier.fillMaxWidth(),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.SpaceBetween
        ) {
            Text(
                value,
                style = MaterialTheme.typography.bodySmall.copy(fontFamily = FontFamily.Monospace),
                modifier = Modifier.weight(1f).padding(top = 2.dp, end = 8.dp),
                maxLines = 3
            )
            IconButton(onClick = { copyToClipboard(context, value) }, modifier = Modifier.size(28.dp)) {
                Icon(
                    Icons.Default.ContentCopy,
                    contentDescription = "Copy",
                    modifier = Modifier.size(16.dp),
                    tint = MaterialTheme.colorScheme.primary
                )
            }
        }
    }
}

@androidx.compose.ui.tooling.preview.Preview(showBackground = true)
@Composable
fun HistoryScreenPreview() {
    val context = androidx.compose.ui.platform.LocalContext.current
    val app = remember(context) {
        object : android.app.Application() {
            init {
                attachBaseContext(context)
            }
        }
    }
    val viewModel = remember(app) { com.jamesatomc.kanariapp.wallet.WalletViewModel(app) }
    com.jamesatomc.kanariapp.ui.theme.KanariAppTheme {
        Surface(modifier = Modifier.fillMaxSize()) {
            HistoryScreen(
                viewModel = viewModel
            )
        }
    }
}