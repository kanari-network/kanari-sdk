package com.jamesatomc.kanariapp.ui.screens

import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.padding
import androidx.compose.runtime.*
import kotlinx.coroutines.launch
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import com.jamesatomc.kanariapp.ui.components.PinVerificationContent
import com.jamesatomc.kanariapp.ui.components.ScaffoldWithBackBar
import com.jamesatomc.kanariapp.ui.components.findFragmentActivity
import com.jamesatomc.kanariapp.ui.components.rememberBiometricAvailable
import com.jamesatomc.kanariapp.ui.components.rememberBiometricPromptLauncher
import com.jamesatomc.kanariapp.wallet.WalletViewModel
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.Button
import androidx.compose.material3.MaterialTheme
import androidx.compose.ui.unit.dp

@Composable
fun UnlockScreen(viewModel: WalletViewModel, onUnlockSuccess: () -> Unit, onBack: () -> Unit) {
    val context = LocalContext.current
    val activity = context.findFragmentActivity()
    val canUseBiometric = rememberBiometricAvailable(viewModel)
    val scope = rememberCoroutineScope()

    val onBiometric = rememberBiometricPromptLauncher(
        activity = activity,
        title = "Unlock Kanari Wallet",
        subtitle = "Use biometrics to unlock",
        onSuccess = {
            scope.launch { if (viewModel.unlockWithBiometric()) onUnlockSuccess() }
        },
    )

    ScaffoldWithBackBar(title = "Unlock Wallet", onBack = onBack) { padding ->
        PinVerificationContent(
            title = "Welcome Back",
            subtitle = "Enter your 6-digit PIN to unlock your wallet",
            onVerifyAsync = { pin -> viewModel.unlock(pin) },
            onSuccess = { _: String -> onUnlockSuccess() },
            biometricEnabled = canUseBiometric,
            onBiometric = onBiometric,
            modifier = Modifier.fillMaxSize().padding(padding)
        )
    }
}

@androidx.compose.ui.tooling.preview.Preview(showBackground = true)
@Composable
fun UnlockScreenPreview() {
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
            UnlockScreen(
                viewModel = viewModel,
                onUnlockSuccess = {},
                onBack = {}
            )
        }
    }
}
