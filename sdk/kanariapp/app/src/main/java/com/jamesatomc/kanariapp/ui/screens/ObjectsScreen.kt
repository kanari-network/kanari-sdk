// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

package com.jamesatomc.kanariapp.ui.screens

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.ContentCopy
import androidx.compose.material.icons.filled.Public
import androidx.compose.material.icons.filled.Refresh
import androidx.compose.material.icons.filled.Search
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.ListItem
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import com.jamesatomc.kanariapp.network.models.ObjectInfo
import com.jamesatomc.kanariapp.network.models.ObjectOwnerKind
import com.jamesatomc.kanariapp.ui.components.ScaffoldWithBackBar
import com.jamesatomc.kanariapp.ui.components.copyToClipboard
import com.jamesatomc.kanariapp.ui.theme.KanariAppTheme
import com.jamesatomc.kanariapp.wallet.WalletViewModel

/** Module path (`package::module`) that an object type belongs to. */
private fun objectGroup(type: String): String {
    val outer = type.substringBefore('<')
    val parts = outer.split("::")
    return if (parts.size >= 2) "${parts[0]}::${parts[1]}" else outer
}

/** Last readable segment of a type, e.g. `Coin<0x2::kanari::KANARI>`. */
private fun objectLabel(type: String): String {
    val outer = type.substringBefore('<')
    val rest = type.removePrefix(outer) // "<...>" generics or empty
    return outer.substringAfterLast("::") + rest
}

private fun ownerLabel(obj: ObjectInfo): String = when (obj.ownerKind) {
    is ObjectOwnerKind.AddressOwner -> "Owned"
    is ObjectOwnerKind.Shared -> "Shared"
    ObjectOwnerKind.Immutable -> "Immutable"
    is ObjectOwnerKind.ObjectOwner -> "Owned"
    null -> "Owned"
}

/**
 * All on-chain objects owned by the active wallet, grouped by module.
 * Tap a row (or its copy button) to copy the object id.
 */
@Composable
fun ObjectsScreen(viewModel: WalletViewModel, onBack: () -> Unit) {
    val accountInfo by viewModel.accountInfo.collectAsStateWithLifecycle()
    val isLoading by viewModel.isLoading.collectAsStateWithLifecycle()
    val context = LocalContext.current
    var query by remember { mutableStateOf("") }
    var selectedObject by remember { mutableStateOf<ObjectInfo?>(null) }

    val objects = accountInfo?.ownedObjects ?: emptyList()
    val needle = query.trim().removePrefix("0x")
    val filtered = if (needle.isEmpty()) objects else objects.filter {
        it.getEffectiveType().contains(needle, ignoreCase = true) ||
                it.id.contains(needle, ignoreCase = true)
    }
    val groups = filtered
        .groupBy { objectGroup(it.getEffectiveType()) }
        .toList()
        .sortedBy { it.first }

    ScaffoldWithBackBar(title = "Objects", onBack = onBack) { padding ->
        Column(
            Modifier
                .fillMaxSize()
                .padding(padding)
                .padding(horizontal = 16.dp),
        ) {
            Row(verticalAlignment = Alignment.CenterVertically) {
                OutlinedTextField(
                    value = query,
                    onValueChange = { query = it },
                    placeholder = { Text("Search type or id") },
                    leadingIcon = { Icon(Icons.Default.Search, contentDescription = null) },
                    singleLine = true,
                    shape = RoundedCornerShape(14.dp),
                    modifier = Modifier.weight(1f),
                )
                IconButton(onClick = { viewModel.refreshBalance() }) {
                    Icon(Icons.Default.Refresh, contentDescription = "Refresh")
                }
            }
            Spacer(Modifier.height(8.dp))
            Text(
                "${filtered.size} of ${objects.size} objects",
                style = MaterialTheme.typography.labelMedium,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
            Spacer(Modifier.height(8.dp))

            when {
                isLoading && objects.isEmpty() -> Box(
                    Modifier.fillMaxSize(),
                    contentAlignment = Alignment.Center,
                ) { CircularProgressIndicator() }

                groups.isEmpty() -> Box(
                    Modifier.fillMaxSize().padding(32.dp),
                    contentAlignment = Alignment.Center,
                ) {
                    Text(
                        if (query.isBlank()) "No objects owned by this wallet"
                        else "No objects match \"$query\"",
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                }

                else -> LazyColumn(
                    contentPadding = PaddingValues(bottom = 24.dp),
                    verticalArrangement = Arrangement.spacedBy(4.dp),
                ) {
                    groups.forEach { (group, groupedObjects) ->
                        item(key = "header-$group") {
                            Row(
                                modifier = Modifier
                                    .fillMaxWidth()
                                    .padding(top = 16.dp, bottom = 6.dp),
                                verticalAlignment = Alignment.CenterVertically,
                            ) {
                                Text(
                                    group,
                                    style = MaterialTheme.typography.titleSmall.copy(
                                        fontWeight = FontWeight.Bold,
                                    ),
                                    color = MaterialTheme.colorScheme.primary,
                                    modifier = Modifier.weight(1f),
                                )
                                Surface(
                                    color = MaterialTheme.colorScheme.secondaryContainer,
                                    shape = RoundedCornerShape(50),
                                ) {
                                    Text(
                                        "${groupedObjects.size}",
                                        style = MaterialTheme.typography.labelMedium,
                                        color = MaterialTheme.colorScheme.onSecondaryContainer,
                                        modifier = Modifier.padding(horizontal = 10.dp, vertical = 4.dp),
                                    )
                                }
                            }
                        }
                        items(groupedObjects, key = { it.id }) { obj ->
                            ObjectRow(
                                obj = obj,
                                onClick = { selectedObject = obj },
                                onCopy = {
                                    copyToClipboard(context, obj.id, toast = "Object id copied")
                                },
                            )
                        }
                    }
                }
            }
        }
    }

    selectedObject?.let { obj ->
        AlertDialog(
            onDismissRequest = { selectedObject = null },
            containerColor = MaterialTheme.colorScheme.surfaceContainerHigh,
            shape = RoundedCornerShape(28.dp),
            title = {
                Text(
                    objectLabel(obj.getEffectiveType()),
                    style = MaterialTheme.typography.titleLarge.copy(fontWeight = FontWeight.Bold),
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                )
            },
            text = {
                Column(
                    modifier = Modifier
                        .fillMaxWidth()
                        .heightIn(max = 480.dp)
                        .verticalScroll(rememberScrollState()),
                    verticalArrangement = Arrangement.spacedBy(10.dp),
                ) {
                    ObjectDetailField("Type", obj.getEffectiveType(), monospace = true)
                    ObjectDetailField("Object ID", obj.id, monospace = true) {
                        copyToClipboard(context, obj.id, toast = "Object id copied")
                    }
                    ObjectDetailField("Owner", obj.owner, monospace = true)
                    ObjectDetailField("Ownership", ownerLabel(obj))
                    ObjectDetailField("Version", obj.version.toString())
                    obj.digest?.takeIf { it.isNotBlank() }?.let { digest ->
                        ObjectDetailField("Digest", digest, monospace = true)
                    }
                    ObjectDetailField("Data", "${obj.data.size} bytes")
                    if (obj.data.isNotEmpty()) {
                        val preview = obj.data.take(32).joinToString(" ") {
                            (it and 0xff).toString(16).padStart(2, '0')
                        }
                        ObjectDetailField(
                            "Raw data preview (first ${minOf(obj.data.size, 32)} bytes, hex)",
                            preview,
                            monospace = true,
                        )
                    }
                }
            },
            confirmButton = {
                TextButton(onClick = { selectedObject = null }) {
                    Text("Close")
                }
            },
        )
    }
}

@Composable
private fun ObjectRow(obj: ObjectInfo, onClick: () -> Unit, onCopy: () -> Unit) {
    Surface(
        onClick = onClick,
        color = MaterialTheme.colorScheme.surfaceContainer,
        shape = RoundedCornerShape(14.dp),
        modifier = Modifier.fillMaxWidth(),
    ) {
        ListItem(
            supportingContent = {
                Column(verticalArrangement = Arrangement.spacedBy(4.dp)) {
                    Text(
                        obj.getEffectiveType(),
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                        maxLines = 2,
                        overflow = TextOverflow.Ellipsis,
                    )
                    Text(
                        "ID  ${obj.id.take(14)}…${obj.id.takeLast(8)}",
                        style = MaterialTheme.typography.bodySmall.copy(
                            fontFamily = FontFamily.Monospace,
                            fontWeight = FontWeight.Medium,
                        ),
                        color = MaterialTheme.colorScheme.primary,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                    Text(
                        "Version ${obj.version}  ·  ${ownerLabel(obj)}",
                        style = MaterialTheme.typography.labelMedium,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                }
            },
            leadingContent = {
                Icon(Icons.Default.Public, contentDescription = null)
            },
            trailingContent = {
                IconButton(onClick = onCopy) {
                    Icon(Icons.Default.ContentCopy, contentDescription = "Copy object id")
                }
            },
            modifier = Modifier.padding(vertical = 2.dp),
        ) {
            Text(
                objectLabel(obj.getEffectiveType()),
                style = MaterialTheme.typography.bodyMedium.copy(fontWeight = FontWeight.SemiBold),
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
            )
        }
    }
}

@Composable
private fun ObjectDetailField(
    label: String,
    value: String,
    monospace: Boolean = false,
    onCopy: (() -> Unit)? = null,
) {
    Surface(
        color = MaterialTheme.colorScheme.surfaceContainerHighest,
        shape = RoundedCornerShape(12.dp),
        modifier = Modifier.fillMaxWidth(),
    ) {
        Column(
            modifier = Modifier.padding(12.dp),
            verticalArrangement = Arrangement.spacedBy(4.dp),
        ) {
            Text(
                label,
                style = MaterialTheme.typography.labelSmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
            Row(verticalAlignment = Alignment.CenterVertically) {
                Text(
                    value,
                    style = MaterialTheme.typography.bodySmall.copy(
                        fontFamily = if (monospace) FontFamily.Monospace else FontFamily.Default,
                        fontWeight = FontWeight.Medium,
                    ),
                    color = MaterialTheme.colorScheme.onSurface,
                    modifier = Modifier.weight(1f),
                )
                if (onCopy != null) {
                    IconButton(onClick = onCopy) {
                        Icon(Icons.Default.ContentCopy, contentDescription = "Copy $label")
                    }
                }
            }
        }
    }
}

@androidx.compose.ui.tooling.preview.Preview(showBackground = true)
@Composable
fun ObjectsScreenPreview() {
    val context = LocalContext.current
    val app = remember(context) {
        object : android.app.Application() {
            init {
                attachBaseContext(context)
            }
        }
    }
    val viewModel = remember(app) { WalletViewModel(app) }
    KanariAppTheme {
        Surface(modifier = Modifier.fillMaxSize()) {
            ObjectsScreen(
                viewModel = viewModel,
                onBack = {}
            )
        }
    }
}
