package com.jamesatomc.kanariapp

import android.annotation.SuppressLint
import android.app.Activity
import android.os.SystemClock
import android.os.Bundle
import androidx.activity.compose.BackHandler
import androidx.activity.compose.setContent
import androidx.core.view.WindowCompat
import androidx.compose.animation.*
import androidx.compose.animation.core.tween
import androidx.compose.runtime.*
import androidx.compose.ui.platform.LocalContext
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import androidx.lifecycle.viewmodel.compose.viewModel
import androidx.navigation.compose.NavHost
import androidx.navigation.compose.composable
import androidx.navigation.compose.rememberNavController
import androidx.fragment.app.FragmentActivity
import com.jamesatomc.kanariapp.ui.screens.*
import com.jamesatomc.kanariapp.ui.theme.KanariAppTheme
import com.jamesatomc.kanariapp.compose.KeyGenerationScreen
import com.jamesatomc.kanariapp.ui.navigation.BackPressGate
import com.jamesatomc.kanariapp.wallet.WalletViewModel

class MainActivity : FragmentActivity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        Thread.setDefaultUncaughtExceptionHandler { _, e -> android.util.Log.e("KanariApp", "Uncaught", e) }
        System.setProperty("jna.nosys", "true")
        WindowCompat.enableEdgeToEdge(window)
        setContent {
            val viewModel: WalletViewModel = viewModel()
            val themeMode by viewModel.themeMode.collectAsStateWithLifecycle()
            KanariAppTheme(themeMode = themeMode) {
                MainNavigation(viewModel = viewModel)
            }
        }
    }
}

@SuppressLint("ContextCastToActivity")
@Composable
fun MainNavigation(viewModel: WalletViewModel) {
    val navController = rememberNavController()
    val backPressGate = remember { BackPressGate() }
    val activity = LocalContext.current as? Activity
    val isUnlocked by viewModel.isUnlocked.collectAsStateWithLifecycle()
    val wallets by viewModel.wallets.collectAsStateWithLifecycle()

    // Start destination logic
    val startDestination = remember(isUnlocked, wallets) {
        if (isUnlocked) Screen.Main.route else Screen.Welcome.route
    }

    val handleBack = {
        if (backPressGate.shouldHandle(SystemClock.elapsedRealtime())) {
            if (!navController.popBackStack()) {
                checkNotNull(activity) { "MainNavigation requires an Activity context" }.finish()
            }
        }
    }
    BackHandler(onBack = handleBack)

    NavHost(navController = navController, startDestination = startDestination) {
        composable(
            Screen.Welcome.route,
            enterTransition = { fadeIn(tween(300)) },
            exitTransition = { fadeOut(tween(200)) }
        ) {
            WelcomeScreen(
                viewModel = viewModel,
                onNavigateToWalletGen = { navController.navigate(Screen.WalletGeneration.route) },
                onNavigateToUnlock = { navController.navigate(Screen.Unlock.route) },
                onLoginSuccess = {
                    navController.navigate(Screen.Main.route) {
                        popUpTo(Screen.Welcome.route) { inclusive = true }
                    }
                }
            )
        }
        composable(Screen.Main.route) {
            MainScreen(
                navController = navController,
                viewModel = viewModel,
                onLogout = {
                    viewModel.logout()
                    navController.navigate(Screen.Welcome.route) {
                        popUpTo(Screen.Main.route) { inclusive = true }
                    }
                }
            )
        }
        composable(Screen.Dashboard.route) {
            DashboardScreen(
                viewModel = viewModel,
                onNavigateToReceive = { navController.navigate(Screen.Receive.route) },
                onNavigateToSettings = { navController.navigate(Screen.Settings.route) },
                onNavigateToSend = { /* Handled in MainScreen bottom nav */ },
                onNavigateToWalletGen = { navController.navigate(Screen.WalletGeneration.route) },
                onNavigateToNfts = { navController.navigate(Screen.Nfts.route) },
                onNavigateToKrc1155 = { navController.navigate(Screen.Krc1155.route) },
                onNavigateToObjects = { navController.navigate(Screen.Objects.route) },
                onNavigateToDeepBook = { navController.navigate(Screen.DeepBook.route) },
                onNavigateToEscrow = { navController.navigate(Screen.Escrow.route) }
            )
        }
        composable(Screen.Receive.route) {
            ReceiveScreen(viewModel = viewModel, onBack = handleBack)
        }
        composable(Screen.Nfts.route) {
            NftScreen(viewModel = viewModel, onBack = handleBack)
        }
        composable(Screen.Krc1155.route) {
            Krc1155Screen(viewModel = viewModel, onBack = handleBack)
        }
        composable(Screen.Objects.route) {
            ObjectsScreen(viewModel = viewModel, onBack = handleBack)
        }
        composable(Screen.DeepBook.route) {
            DeepBookScreen(
                viewModel = viewModel,
                onBack = handleBack
            )
        }
        composable(Screen.Escrow.route) {
            EscrowScreen(
                viewModel = viewModel,
                onBack = handleBack
            )
        }
        composable(Screen.Settings.route) {
            SettingsScreen(
                viewModel = viewModel,
                onLogout = {
                    viewModel.logout()
                    navController.navigate(Screen.Welcome.route) {
                        popUpTo(Screen.Dashboard.route) { inclusive = true }
                    }
                },
                onBack = handleBack
            )
        }
        composable(Screen.WalletGeneration.route) {
            KeyGenerationScreen(
                viewModel = viewModel,
                onBack = handleBack
            )
        }
        composable(Screen.Unlock.route) {
            UnlockScreen(
                viewModel = viewModel,
                onUnlockSuccess = {
                    navController.navigate(Screen.Main.route) {
                        popUpTo(Screen.Welcome.route) { inclusive = true }
                    }
                },
                onBack = handleBack
            )
        }
    }
}