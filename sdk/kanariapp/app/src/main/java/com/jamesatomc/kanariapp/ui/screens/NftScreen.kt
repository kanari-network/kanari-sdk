package com.jamesatomc.kanariapp.ui.screens

import androidx.compose.foundation.layout.*
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.filled.ArrowBack
import androidx.compose.material.icons.automirrored.filled.Send
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.TopAppBar
import androidx.compose.material3.TopAppBarDefaults
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import com.jamesatomc.kanariapp.network.models.OwnedNft
import com.jamesatomc.kanariapp.ui.components.CollectibleCard
import com.jamesatomc.kanariapp.ui.components.CollectibleDetailDialog
import com.jamesatomc.kanariapp.ui.components.CollectibleEmptyState
import com.jamesatomc.kanariapp.ui.components.CollectibleGrid
import com.jamesatomc.kanariapp.ui.components.ErrorBanner
import com.jamesatomc.kanariapp.ui.components.RecipientAddressField
import com.jamesatomc.kanariapp.ui.components.LoadingButton
import com.jamesatomc.kanariapp.ui.components.SendCountdownDialog
import com.jamesatomc.kanariapp.ui.components.SendSuccessOverlay
import com.jamesatomc.kanariapp.ui.components.WalletSelector
import com.jamesatomc.kanariapp.ui.theme.KanariColors
import com.jamesatomc.kanariapp.wallet.WalletViewModel
import kotlinx.coroutines.launch

/**
 * "My NFTs": every NFT-like object owned by the active wallet, with a detail
 * + send flow. Sending builds the canonical
 * `0x2::transfer::public_transfer<T>(obj, recipient)` call server-side and
 * signs it locally, so both key wallets and zklogin sessions can transfer.
 */
@Composable
fun NftScreen(
    viewModel: WalletViewModel,
    onBack: () -> Unit,
    modifier: Modifier = Modifier
) {
    val nfts by viewModel.ownedNfts.collectAsStateWithLifecycle()
    val activeWallet by viewModel.activeWallet.collectAsStateWithLifecycle()
    val wallets by viewModel.wallets.collectAsStateWithLifecycle()
    val isLoading by viewModel.isLoading.collectAsStateWithLifecycle()
    val error by viewModel.error.collectAsStateWithLifecycle()
    val scope = rememberCoroutineScope()

    var selectedNft by remember { mutableStateOf<OwnedNft?>(null) }
    var sendingNft by remember { mutableStateOf<OwnedNft?>(null) }
    var recipientInput by remember { mutableStateOf("") }
    var isSending by remember { mutableStateOf(false) }
    var sendStatus by remember { mutableStateOf<String?>(null) }
    // Armed NFT send: (recipient, nft) waiting on the 10-second countdown
    // dialog before anything touches the network.
    var pendingNftSend by remember { mutableStateOf<Pair<String, OwnedNft>?>(null) }
    // Non-null while the Slush-style success overlay is showing.
    var nftSuccess by remember { mutableStateOf<String?>(null) }
    Scaffold(
        modifier = modifier,
        topBar = {
            TopAppBar(
                title = { Text("My NFTs") },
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
                selectedNft = null
                sendingNft = null
                sendStatus = null
                viewModel.switchWallet(wallet)
            }
            error?.let { ErrorBanner(error = it) }

            when {
                activeWallet == null -> {
                    CollectibleEmptyState(text = "No wallet selected — create or unlock a wallet first")
                }

                isLoading && nfts.isEmpty() -> {
                    Box(Modifier.fillMaxSize(), contentAlignment = Alignment.Center) {
                        androidx.compose.material3.CircularProgressIndicator()
                    }
                }

                nfts.isEmpty() -> {
                    CollectibleEmptyState(text = "No NFTs in this wallet yet")
                }

                else -> {
                    CollectibleGrid(items = nfts, key = { it.objectId }) { nft ->
                        CollectibleCard(
                            imageUrl = nft.imageUrl,
                            imageDescription = nft.displayName,
                            badge = "NFT COLLECTIBLE",
                            title = nft.displayName,
                            onClick = { selectedNft = nft },
                        ) {
                            Text(
                                nft.shortType,
                                style = MaterialTheme.typography.labelSmall,
                                color = MaterialTheme.colorScheme.onSurfaceVariant,
                                maxLines = 1,
                                overflow = TextOverflow.Ellipsis
                            )
                            Text(
                                "ID · ${nft.objectId.takeLast(8)}",
                                style = MaterialTheme.typography.labelSmall.copy(fontFamily = FontFamily.Monospace),
                                color = MaterialTheme.colorScheme.onSurfaceVariant,
                                maxLines = 1
                            )
                        }
                    }
                }
            }
        }
    }

    // Detail view
    selectedNft?.let { nft ->
        CollectibleDetailDialog(
            title = nft.displayName,
            imageUrl = nft.imageUrl,
            typeLabel = nft.shortType,
            description = nft.parsed?.description,
            onDismiss = { selectedNft = null },
            onSend = {
                sendingNft = nft
                sendStatus = null
                selectedNft = null
            }
        ) {
            if (nft.attributes.isNotEmpty()) {
                Text(
                    "Attributes",
                    style = MaterialTheme.typography.labelLarge.copy(fontWeight = FontWeight.Bold),
                    color = MaterialTheme.colorScheme.onSurfaceVariant
                )
                Surface(
                    color = MaterialTheme.colorScheme.surfaceContainer,
                    shape = RoundedCornerShape(16.dp),
                    modifier = Modifier.fillMaxWidth()
                ) {
                    Column(
                        modifier = Modifier.padding(12.dp),
                        verticalArrangement = Arrangement.spacedBy(6.dp)
                    ) {
                        nft.attributes.forEach { (key, value) ->
                            Row(
                                Modifier.fillMaxWidth(),
                                horizontalArrangement = Arrangement.SpaceBetween
                            ) {
                                Text(
                                    key,
                                    style = MaterialTheme.typography.bodySmall.copy(fontWeight = FontWeight.SemiBold),
                                    color = MaterialTheme.colorScheme.onSurfaceVariant
                                )
                                Text(
                                    value,
                                    style = MaterialTheme.typography.bodySmall.copy(fontWeight = FontWeight.Bold),
                                    color = MaterialTheme.colorScheme.onSurface
                                )
                            }
                        }
                    }
                }
            }
            Surface(
                color = MaterialTheme.colorScheme.surfaceContainerHighest,
                shape = RoundedCornerShape(12.dp),
                modifier = Modifier.fillMaxWidth()
            ) {
                Column(Modifier.padding(10.dp)) {
                    Text(
                        "Object ID",
                        style = MaterialTheme.typography.labelSmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant
                    )
                    Spacer(Modifier.height(2.dp))
                    Text(
                        nft.objectId,
                        style = MaterialTheme.typography.bodySmall.copy(
                            fontFamily = FontFamily.Monospace,
                            fontWeight = FontWeight.Medium
                        ),
                        color = MaterialTheme.colorScheme.primary,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis
                    )
                }
            }
        }
    }

    // Send flow
    sendingNft?.let { nft ->
        AlertDialog(
            onDismissRequest = { if (!isSending) sendingNft = null },
            title = { Text("Send NFT", fontWeight = FontWeight.Bold) },
            text = {
                Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                    Text(
                        "Send \"${nft.displayName}\" to another address. The transfer is final once confirmed.",
                        style = MaterialTheme.typography.bodyMedium
                    )
                    sendStatus?.let {
                        Text(
                            it,
                            style = MaterialTheme.typography.bodySmall,
                            color = if (it.startsWith("Sent")) MaterialTheme.colorScheme.primary
                            else MaterialTheme.colorScheme.error
                        )
                    }
                    RecipientAddressField(
                        value = recipientInput,
                        onValueChange = { recipientInput = it.trimStart() },
                        wallets = wallets,
                        modifier = Modifier.fillMaxWidth()
                    )
                }
            },
            confirmButton = {
                LoadingButton(
                    onClick = {
                        val recipient = recipientInput.trim()
                        if (recipient.isBlank() || !recipient.startsWith("0x")) {
                            sendStatus = "Enter a valid 0x address"
                        } else {
                            // Validation passed — arm the countdown; the real
                            // send runs from SendCountdownDialog's onConfirmed.
                            pendingNftSend = recipient to nft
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
                TextButton(onClick = { if (!isSending) sendingNft = null }) { Text("Cancel") }
            }
        )
    }

    pendingNftSend?.let { (to, target) ->
        SendCountdownDialog(
            title = "Confirm NFT send",
            detail = "Sending \"${target.displayName}\" to " +
                    "${to.take(12)}\u2026${to.takeLast(6)}",
            onCancel = { pendingNftSend = null },
            onConfirmed = {
                pendingNftSend = null
                isSending = true
                sendStatus = null
                scope.launch {
                    if (viewModel.sendNft(to, target.objectId)) {
                        isSending = false
                        sendingNft = null
                        recipientInput = ""
                        nftSuccess = "\"${target.displayName}\" sent to " +
                                "${to.take(10)}\u2026${to.takeLast(6)}"
                    } else {
                        sendStatus = viewModel.error.value ?: "Transfer failed"
                        isSending = false
                    }
                }
            },
        )
    }

    nftSuccess?.let { message ->
        SendSuccessOverlay(
            summary = message,
            onDone = { nftSuccess = null },
        )
    }
}

@androidx.compose.ui.tooling.preview.Preview(showBackground = true)
@Composable
fun NftScreenPreview() {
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
            NftScreen(
                viewModel = viewModel,
                onBack = {}
            )
        }
    }
}
