package com.jamesatomc.kanariapp.ui.screens

import androidx.compose.foundation.layout.*
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.filled.ArrowBack
import androidx.compose.material.icons.automirrored.filled.Send
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import com.jamesatomc.kanariapp.network.models.OwnedKrc1155Balance
import com.jamesatomc.kanariapp.ui.components.CollectibleCard
import com.jamesatomc.kanariapp.ui.components.CollectibleDetailDialog
import com.jamesatomc.kanariapp.ui.components.CollectibleEmptyState
import com.jamesatomc.kanariapp.ui.components.CollectibleGrid
import com.jamesatomc.kanariapp.ui.components.ErrorBanner
import com.jamesatomc.kanariapp.ui.components.LoadingButton
import com.jamesatomc.kanariapp.ui.components.RecipientAddressField
import com.jamesatomc.kanariapp.ui.components.SendCountdownDialog
import com.jamesatomc.kanariapp.ui.components.SendSuccessOverlay
import com.jamesatomc.kanariapp.ui.components.WalletSelector
import com.jamesatomc.kanariapp.ui.theme.KanariColors
import com.jamesatomc.kanariapp.wallet.WalletViewModel
import kotlinx.coroutines.launch

data class Krc1155Group(
    val tokenType: String?,
    val name: String?,
    val description: String?,
    val imageUrl: String?,
    val totalSupply: Long?,
    val maxSupply: Long?,
    val balances: List<OwnedKrc1155Balance>,
) {
    val totalAmount: Long get() = balances.sumOf { it.amount ?: 0L }
}

@Composable
fun Krc1155Screen(
    viewModel: WalletViewModel,
    onBack: () -> Unit,
    modifier: Modifier = Modifier
) {
    val balances by viewModel.ownedKrc1155Balances.collectAsStateWithLifecycle()
    val activeWallet by viewModel.activeWallet.collectAsStateWithLifecycle()
    val wallets by viewModel.wallets.collectAsStateWithLifecycle()
    val isLoading by viewModel.isLoading.collectAsStateWithLifecycle()
    val error by viewModel.error.collectAsStateWithLifecycle()
    val scope = rememberCoroutineScope()

    val groups = remember(balances) {
        balances.groupBy { it.tokenType ?: it.objectId ?: "" }
            .map { (key, list) ->
                Krc1155Group(
                    tokenType = key,
                    name = list.firstOrNull()?.name,
                    description = list.firstOrNull()?.description,
                    imageUrl = list.firstOrNull()?.imageUrl,
                    totalSupply = list.firstOrNull()?.totalSupply,
                    maxSupply = list.firstOrNull()?.maxSupply,
                    balances = list,
                )
            }
    }

    var selectedGroup by remember { mutableStateOf<Krc1155Group?>(null) }
    var sendingGroup by remember { mutableStateOf<Krc1155Group?>(null) }
    var recipientInput by remember { mutableStateOf("") }
    var amountInput by remember { mutableStateOf("") }
    var isSending by remember { mutableStateOf(false) }
    var sendStatus by remember { mutableStateOf<String?>(null) }
    var pendingSend by remember { mutableStateOf<Triple<String, Long, Krc1155Group>?>(null) }
    var success by remember { mutableStateOf<String?>(null) }
    Scaffold(
        modifier = modifier,
        topBar = {
            TopAppBar(
                title = { Text("KRC-1155 Balances") },
                navigationIcon = {
                    IconButton(onClick = onBack) {
                        Icon(Icons.AutoMirrored.Filled.ArrowBack, contentDescription = "Back")
                    }
                },
                colors = TopAppBarDefaults.topAppBarColors(
                    containerColor = MaterialTheme.colorScheme.background
                )
            )
        },
        containerColor = MaterialTheme.colorScheme.background
    ) { padding ->
        Column(
            Modifier
                .fillMaxSize()
                .padding(padding)
                .padding(16.dp)
        ) {
            WalletSelector(wallets, activeWallet) { wallet ->
                selectedGroup = null
                sendingGroup = null
                sendStatus = null
                viewModel.switchWallet(wallet)
            }
            error?.let { ErrorBanner(error = it) }

            when {
                activeWallet == null ->
                    CollectibleEmptyState("No wallet selected — create or unlock a wallet first")

                isLoading && balances.isEmpty() -> Box(
                    Modifier.fillMaxSize(),
                    contentAlignment = Alignment.Center
                ) {
                    CircularProgressIndicator()
                }

                groups.isEmpty() -> CollectibleEmptyState("No KRC-1155 balances found.")

                else -> {
                    CollectibleGrid(
                        items = groups,
                        key = { it.tokenType ?: it.balances.firstOrNull()?.objectId ?: "" }
                    ) { group ->
                        CollectibleCard(
                            imageUrl = group.imageUrl,
                            imageDescription = group.name,
                            badge = "KRC-1155",
                            title = group.name ?: "KRC-1155 Token",
                            onClick = { selectedGroup = group },
                        ) {
                            Column(verticalArrangement = Arrangement.spacedBy(2.dp)) {
                                Text(
                                    "TOTAL",
                                    style = MaterialTheme.typography.labelSmall,
                                    color = MaterialTheme.colorScheme.onSurfaceVariant
                                )
                                Text(
                                    group.totalAmount.toString(),
                                    style = MaterialTheme.typography.titleMedium.copy(fontWeight = FontWeight.Bold),
                                    color = MaterialTheme.colorScheme.primary
                                )
                            }
                            if (group.maxSupply != null) {
                                Text(
                                    "Max supply · ${group.maxSupply}",
                                    style = MaterialTheme.typography.labelSmall,
                                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                                    maxLines = 1,
                                    overflow = TextOverflow.Ellipsis
                                )
                            }
                        }
                    }
                }
            }
        }
    }

    selectedGroup?.let { group ->
        CollectibleDetailDialog(
            title = group.name ?: "KRC-1155 Token",
            imageUrl = group.imageUrl,
            typeLabel = group.tokenType ?: "KRC-1155",
            description = group.description,
            onDismiss = { selectedGroup = null },
            onSend = {
                selectedGroup = null
                sendingGroup = group
                recipientInput = ""
                amountInput = group.totalAmount.toString()
                sendStatus = null
            }
        ) {
            Surface(
                color = MaterialTheme.colorScheme.surfaceContainerHighest,
                shape = RoundedCornerShape(12.dp),
                modifier = Modifier.fillMaxWidth()
            ) {
                Column(
                    Modifier.padding(12.dp),
                    verticalArrangement = Arrangement.spacedBy(8.dp)
                ) {
                    Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.SpaceBetween) {
                        Text("Your balance", color = MaterialTheme.colorScheme.onSurfaceVariant)
                        Text(
                            group.totalAmount.toString(),
                            fontWeight = FontWeight.Bold,
                            color = MaterialTheme.colorScheme.primary
                        )
                    }
                    group.totalSupply?.let { totalSupply ->
                        Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.SpaceBetween) {
                            Text("Total supply", color = MaterialTheme.colorScheme.onSurfaceVariant)
                            Text(totalSupply.toString(), fontWeight = FontWeight.SemiBold)
                        }
                    }
                    group.maxSupply?.let { maxSupply ->
                        Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.SpaceBetween) {
                            Text("Max supply", color = MaterialTheme.colorScheme.onSurfaceVariant)
                            Text(maxSupply.toString(), fontWeight = FontWeight.SemiBold)
                        }
                    }
                }
            }
        }
    }

    sendingGroup?.let { balance ->
        AlertDialog(
            onDismissRequest = { if (!isSending) sendingGroup = null },
            title = { Text("Send KRC-1155", fontWeight = FontWeight.Bold) },
            text = {
                Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                    sendStatus?.let {
                        Text(
                            it,
                            style = MaterialTheme.typography.bodySmall,
                            color = if (it.startsWith("Sent")) MaterialTheme.colorScheme.primary
                            else MaterialTheme.colorScheme.error
                        )
                    }
                    Text("Total available: ${balance.totalAmount}")
                    RecipientAddressField(
                        value = recipientInput,
                        onValueChange = { recipientInput = it },
                        wallets = wallets,
                        modifier = Modifier.fillMaxWidth()
                    )
                    OutlinedTextField(
                        value = amountInput,
                        onValueChange = { amountInput = it.filter { c -> c.isDigit() } },
                        label = { Text("Amount") },
                        singleLine = true,
                        enabled = !isSending,
                        modifier = Modifier.fillMaxWidth()
                    )
                }
            },
            confirmButton = {
                LoadingButton(
                    onClick = {
                        val recipient = recipientInput.trim()
                        val amount = amountInput.toLongOrNull() ?: 0L
                        if (recipient.isBlank() || !recipient.startsWith("0x")) {
                            sendStatus = "Enter a valid 0x address"
                        } else if (amount <= 0) {
                            sendStatus = "Enter a valid amount"
                        } else {
                            pendingSend = Triple(recipient, amount, balance)
                        }
                    },
                    text = "Send",
                    icon = Icons.AutoMirrored.Filled.Send,
                    isLoading = isSending,
                    enabled = !isSending,
                    colors = ButtonDefaults.buttonColors(
                        containerColor = KanariColors.Lime,
                        contentColor = KanariColors.Ink
                    )
                )
            },
            dismissButton = {
                TextButton(onClick = { if (!isSending) sendingGroup = null }) { Text("Cancel") }
            }
        )
    }

    pendingSend?.let { (to, amount, balance) ->
        SendCountdownDialog(
            title = "Confirm KRC-1155 send",
            detail = "Sending $amount of ${balance.name ?: balance.tokenType ?: ""} to " +
                    "${to.take(12)}…${to.takeLast(6)}",
            onCancel = { pendingSend = null },
            onConfirmed = {
                pendingSend = null
                isSending = true
                sendStatus = null
                scope.launch {
                    val tokenType = balance.tokenType
                    if (tokenType.isNullOrBlank()) {
                        sendStatus = "This balance has no token type"
                        isSending = false
                    } else {
                        // One call: the RPC selects the Balance objects that
                        // cover `amount` and joins up to three of them in a
                        // single transaction, like sending a coin.
                        val ok = viewModel.sendKrc1155(to, tokenType, amount)
                        if (ok) {
                            isSending = false
                            sendingGroup = null
                            recipientInput = ""
                            amountInput = ""
                            success = "$amount sent to ${to.take(10)}…${to.takeLast(6)}"
                        } else {
                            sendStatus = viewModel.error.value ?: "Transfer failed"
                            isSending = false
                        }
                    }
                }
            },
        )
    }

    success?.let { message ->
        SendSuccessOverlay(
            summary = message,
            onDone = { success = null },
        )
    }
}

@androidx.compose.ui.tooling.preview.Preview(showBackground = true)
@Composable
fun Krc1155ScreenPreview() {
    val context = androidx.compose.ui.platform.LocalContext.current
    val app = remember(context) {
        object : android.app.Application() {
            init {
                attachBaseContext(context)
            }
        }
    }
    val viewModel = remember(app) { WalletViewModel(app) }
    com.jamesatomc.kanariapp.ui.theme.KanariAppTheme {
        Surface(modifier = Modifier.fillMaxSize()) {
            Krc1155Screen(
                viewModel = viewModel,
                onBack = {}
            )
        }
    }
}