package com.jamesatomc.kanariapp.wallet.zklogin

import android.annotation.SuppressLint
import android.content.Context
import android.os.Build
import androidx.credentials.CredentialManager
import androidx.credentials.GetCredentialRequest
import androidx.credentials.exceptions.GetCredentialCancellationException
import androidx.credentials.exceptions.NoCredentialException
import com.jamesatomc.kanariapp.BuildConfig
import com.google.android.libraries.identity.googleid.GetGoogleIdOption
import com.google.android.libraries.identity.googleid.GoogleIdTokenCredential
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import kotlinx.serialization.SerialName
import kotlinx.serialization.Serializable
import kotlinx.serialization.json.Json
import kotlinx.serialization.json.jsonObject
import kotlinx.serialization.json.jsonPrimitive
import kotlinx.serialization.json.longOrNull
import java.io.File
import java.net.HttpURLConnection
import java.net.URL

/**
 * Google OIDC login bound to an ephemeral key — native Android flow.
 *
 * The old browser + loopback OAuth flow is DELETED: Google rejects it on
 * Android with `400 invalid_request` (Web clients cannot use loopback
 * redirects from an app). This uses Credential Manager + Google Sign-In:
 * the OS returns an `id_token` directly, no browser, no redirect server,
 * no client secret. The `nonce` we pass in comes back inside the JWT, so
 * the ephemeral binding is preserved.
 *
 * Crypto (nonce, JWT verify, address) runs in Rust via the local
 * `kanari-kotlin` FFI (`KanariCrypto.zkLogin*`) — same vectors as the
 * chain, so app and node can never drift. This file owns only the
 * Android glue: credential request, JWKS fetch, session files.
 *
 * 1. Ephemeral key + randomness + nonce (Rust FFI).
 * 2. Credential Manager Google Sign-In with our nonce (OS bottom sheet).
 * 3. Google JWKS fetch + JWT verify + nonce binding (fail-closed, Rust).
 * 4. Salt derived by the salt service (required, no local fallback),
 *    address derivation (Rust) + private session file.
 *
 * Requires an **Android-type** OAuth client ID (package + SHA-1 bound) as
 * the "serverClientId": that is the **Web** client ID of the same project.
 * Google mints the JWT with `aud = serverClientId`.
 */
object ZkLoginAuth {

    const val GOOGLE_JSON_WEB_KEY_SET_URL = "https://www.googleapis.com/oauth2/v3/certs"

    // WEB client ID of this project (becomes the JWT `aud`). Do NOT put the
    // Android-type client ID here: Credential Manager needs the Web ID as
    // `serverClientId`, while the OS authorizes the caller against the
    // sibling Android-type client (package + SHA-1) in the SAME project.
    const val DEFAULT_CLIENT_ID =
        "1041694414791-4e9tgsn3ai7n0bu7296jbm68hsfftjee.apps.googleusercontent.com"

    /**
     * Epochs added to the node's current epoch when no explicit absolute
     * `maxEpoch` is given. Epochs are 24h units derived from checkpoint
     * timestamps, so a two-epoch window guarantees at least ~24h of
     * session validity regardless of where in the current epoch the
     * login happens.
     */
    const val SESSION_EPOCH_WINDOW: Long = 2L

    /**
     * The configured dev node on the operator's own LAN. Plaintext HTTP
     * to exactly this endpoint is tolerated in debug builds only (see
     * [ensureSaltServiceScheme]); release builds remain HTTPS-only.
     */
    const val DEV_SALT_BASE_URL = "http://192.168.1.100:19001"

    @Serializable
    data class Session(
        val version: Int = 1,
        val provider: String = "google",
        val iss: String,
        val aud: String,
        val sub: String,
        val address: String,
        val saltHex: String,
        val ephemeralPubkeyHex: String,
        // 64-byte ephemeral Ed25519+ML-DSA-65 SECRET. Needed only to sign transaction
        // hashes; never leaves this session file (app-private storage).
        val ephemeralSecretHex: String = "",
        val maxEpoch: Long,
        val randomnessHex: String,
        val idToken: String,
        // Provider key set at login time, embedded in each zero-knowledge sign-in bundle so
        // the chain can verify the JWT without dialing out.
        @Suppress("SpellCheckingInspection")
        @SerialName("jwksJson") val jsonWebKeySetJson: String = "",
        val obtainedAtSecs: Long,
        val idTokenExpSecs: Long?,
    )

    private val json = Json { ignoreUnknownKeys = true }

    class AuthException(message: String) : Exception(message)

    /** User dismissed the Google sheet. Callers map this to "canceled", not an error. */
    class CancelledException : Exception("sign-in cancelled")

    data class LoginResult(val session: Session, val sessionFile: File)

    /**
     * Full login via the OS Google sheet. Must be called from a coroutine
     * (suspends on the credential request + network + crypto).
     *
     * The "nonce" binding the ephemeral key travels inside the Google
     * request and comes back as the JWT `nonce` claim; Rust re-checks it
     * fail-closed, so a token minted for another session can never pass.
     */
    suspend fun login(
        context: Context,
        clientId: String = DEFAULT_CLIENT_ID,
        // Absolute expiry epoch baked into the nonce. Null (default)
        // fetches the node's current epoch and extends it by
        // SESSION_EPOCH_WINDOW — an absolute constant would already be
        // expired on a live chain whose epochs are 24h units.
        maxEpoch: Long? = null,
        // REQUIRED (or the pinned dev environment URL when null): the
        // per-account salt is always derived by the salt service at
        // `<base>/zklogin/salt`, so the same Google identity yields
        // the same address on every device and there is no
        // device-local salt fallback. Trust note: that operator's
        // master key determines every served salt (see Rust
        // `salt_service` docs). HTTPS required, loopback/emulator
        // http excepted.
        saltServiceBaseUrl: String? = null,
    ): LoginResult {
        val ffi = com.kanari.kanari_crypto.KanariCrypto
        val saltBase = saltServiceBaseUrl
            ?: com.jamesatomc.kanariapp.network.models.KanariEnvironment.dev.baseUrl
        // Fail fast on a plaintext salt endpoint before any Google
        // sign-in work: the JWT must never cross the wire unencrypted.
        ensureSaltServiceScheme(saltBase)
        val resolvedMaxEpoch = maxEpoch
            ?: (fetchCurrentEpoch(saltBase) + SESSION_EPOCH_WINDOW)
        val prep = ffi.zkLoginPrepareNonce(resolvedMaxEpoch)
        val ephemeralPub = prep.ephemeralPubkey
        val randomness = prep.randomness
        val nonce = prep.nonce

        val idToken = requestGoogleIdToken(context, clientId, nonce)
        val jsonWebKeySetJson = httpGet(GOOGLE_JSON_WEB_KEY_SET_URL)
        val nowSecs = System.currentTimeMillis() / 1000
        // Nonce bound inside Rust (fail-closed); no separate check here.
        val claims =
            ffi.zkLoginVerifyJwt(
                idToken,
                jsonWebKeySetJson,
                ZkLoginCrypto.ISS_GOOGLE,
                clientId,
                nonce,
                nowSecs
            )
        // Address-salt: always derived by the salt service from the
        // operator master key (same Google identity => same salt =>
        // same address on every device). There is deliberately no
        // device-local fallback: if the service is unreachable or
        // rejects the request, login fails closed. The fetched salt
        // is still recorded in the session file for this session.
        val finalSalt = fetchServiceSalt(
            baseUrl = saltBase,
            idToken = idToken,
            ephemeralSecret = prep.ephemeralSecret,
            ephemeralPubkey = ephemeralPub,
            randomness = randomness,
            maxEpoch = resolvedMaxEpoch,
        )
        val finalSaltHex = ZkLoginCrypto.hex(finalSalt)
        val address = ffi.zkLoginDeriveAddress(claims.iss, clientId, claims.sub, finalSalt)
        val session = Session(
            iss = claims.iss,
            aud = clientId,
            sub = claims.sub,
            address = address,
            saltHex = finalSaltHex,
            ephemeralPubkeyHex = ZkLoginCrypto.hex(ephemeralPub),
            ephemeralSecretHex = ZkLoginCrypto.hex(prep.ephemeralSecret),
            maxEpoch = resolvedMaxEpoch,
            randomnessHex = ZkLoginCrypto.hex(randomness),
            idToken = idToken,
            jsonWebKeySetJson = jsonWebKeySetJson,
            obtainedAtSecs = nowSecs,
            idTokenExpSecs = claims.exp,
        )
        return LoginResult(session, saveSession(context, session))
    }

    /**
     * OS Google sheet -> `id_token` with our [nonce] embedded.
     * Throws [CancelledException] on user dismiss, [AuthException] otherwise.
     */
    @SuppressLint("CredManMutableContext")
    private suspend fun requestGoogleIdToken(
        context: Context,
        serverClientId: String,
        nonce: String,
    ): String {
        val option = GetGoogleIdOption.Builder()
            .setServerClientId(serverClientId)
            // Always let the user choose the Google account. Reusing the
            // previously authorized account makes different email attempts
            // to appear to produce the same wallet address.
            .setFilterByAuthorizedAccounts(false)
            .setNonce(nonce)
            .build()
        val request = GetCredentialRequest.Builder()
            .addCredentialOption(option)
            .build()
        val manager = CredentialManager.create(context.applicationContext)
        val result = try {
            manager.getCredential(context, request)
        } catch (_: GetCredentialCancellationException) {
            throw CancelledException()
        } catch (_: NoCredentialException) {
            throw AuthException(
                "no Google account on this device (add one in Settings > Accounts)"
            )
        } catch (e: Exception) {
            throw AuthException(friendlyCredentialError(context, e))
        }
        val google = try {
            GoogleIdTokenCredential.createFrom(result.credential.data)
        } catch (e: Exception) {
            throw AuthException("bad credential response: ${e.message}")
        }
        if (google.idToken.isEmpty()) throw AuthException("empty id_token from Google")
        return google.idToken
    }

    /**
     * Translate Play-services status codes into the console fix that
     * actually unblocks the user. 28444 = the OS found no Android-type
     * OAuth client matching (package, SHA-1) of THIS app, so we print
     * both values for copy-paste into the console.
     */
    private fun friendlyCredentialError(context: Context, e: Exception): String {
        val msg = e.message ?: e.javaClass.simpleName
        if (msg.contains("28444")) {
            val (pkg, sha1) = appIdentity(context)
            return "Google console is not set up for this app. Create an " +
                    "Android-type OAuth client with package=$pkg SHA-1=$sha1 " +
                    "in the SAME project as the Web client, then retry. ($msg)"
        }
        return "credential request failed: $msg"
    }

    /** Package + SHA-1 of the actually-running app (what Google checks). */
    fun appIdentity(context: Context): Pair<String, String> {
        val pkg = context.packageName

        @Suppress("DEPRECATION")
        val signers = if (Build.VERSION.SDK_INT >= 28) {
            context.packageManager
                .getPackageInfo(pkg, android.content.pm.PackageManager.GET_SIGNING_CERTIFICATES)
                .signingInfo?.apkContentsSigners
        } else {
            @Suppress("DEPRECATION")
            context.packageManager
                .getPackageInfo(pkg, android.content.pm.PackageManager.GET_SIGNATURES)
                .signatures
        } ?: emptyArray()
        val sha1 = signers.firstOrNull()?.toByteArray()?.let { cert ->
            val digest =
                java.security.MessageDigest.getInstance("SHA-1").digest(cert)
            digest.joinToString(":") { "%02X".format(it) }
        } ?: "<unknown>"
        return pkg to sha1
    }

    /** Max JWKS payload we buffer (Google answers in KiBs; same cap as the CLI). */
    internal const val MAX_HTTP_BYTES: Int = 256 * 1024

    private suspend fun httpGet(url: String): String = withContext(Dispatchers.IO) {
        httpGetCapped(url, MAX_HTTP_BYTES)
    }

    /**
     * Capped GET: a lying Content-Length (or chunked flood) must not OOM
     * the app — the streaming cap below is the real guard, checked on
     * every chunk, not just the header.
     */
    internal fun httpGetCapped(url: String, maxBytes: Int): String {
        val conn = URL(url).openConnection() as HttpURLConnection
        try {
            conn.connectTimeout = 15000
            conn.readTimeout = 15000
            conn.requestMethod = "GET"
            val code = conn.responseCode
            if (code !in 200..299) throw AuthException("GET $url failed: HTTP $code")
            val declared = conn.getHeaderField("Content-Length")?.toLongOrNull()
            if (declared != null && declared > maxBytes) {
                throw AuthException("GET $url failed: response too large ($declared bytes)")
            }
            val out = java.io.ByteArrayOutputStream()
            val buf = ByteArray(8192)
            var total = 0
            try {
                while (true) {
                    val n = conn.inputStream.read(buf)
                    if (n < 0) break
                    total += n
                    if (total > maxBytes) {
                        throw AuthException("GET $url failed: response too large (>${maxBytes} bytes)")
                    }
                    out.write(buf, 0, n)
                }
            } catch (e: AuthException) {
                throw e
            } catch (e: java.io.IOException) {
                // Truncated stream, reset, timeout: never leak raw transport
                // errors (or half-bodies) to login logic — fail closed.
                throw AuthException("GET $url failed: ${e.message}")
            }
            return out.toString("UTF-8")
        } finally {
            conn.disconnect()
        }
    }

    // --- session files (app-private storage = owner-only by sandbox) ---

    fun sessionDir(context: Context): File =
        File(context.filesDir, "zklogin").apply { mkdirs() }

    fun sessionFile(context: Context, address: String): File {
        val safe = address.filter { it.isDigit() || it in 'a'..'f' || it in 'A'..'F' }
        require(safe.isNotEmpty()) { "invalid session address" }
        return File(sessionDir(context), "$safe.json")
    }

    /**
     * Atomic write (tmp + rename): a kill mid-write must never leave a torn
     * session file behind, otherwise the next login fails on corrupt JSON.
     */
    private fun atomicWriteText(file: File, text: String) {
        val tmp = File(file.parent, "${file.name}.tmp")
        tmp.writeText(text)
        if (!tmp.renameTo(file)) {
            // Same-filesystem rename should not fail; fall back to direct
            // write rather than losing the session.
            file.writeText(text)
            try {
                tmp.delete()
            } catch (_: Exception) {
            }
        }
    }

    fun saveSession(context: Context, session: Session): File {
        val file = sessionFile(context, session.address)
        atomicWriteText(file, json.encodeToString(Session.serializer(), session))
        return file
    }

    fun loadSession(context: Context, address: String): Session {
        val file = sessionFile(context, address)
        if (!file.exists()) throw AuthException("no session for $address")
        try {
            return json.decodeFromString(Session.serializer(), file.readText())
        } catch (_: Exception) {
            throw AuthException("session file is corrupt — sign in with Google again")
        }
    }

    // No device-local salt store: the salt is always derived by the
    // salt service at login (see login). Stale _salts.json files
    // from older builds are ignored.

    /**
     * Salt-service endpoints carry the JWT under an ephemeral-key
     * signature, and the epoch fetch runs against the same host: HTTPS
     * is required everywhere except loopback/emulator HTTP and the
     * debug-only configured dev node (see [DEV_SALT_BASE_URL]). Enforced
     * up front in [login] (fail fast, before any Google sign-in) and
     * again at the salt fetch itself as defense in depth.
     */
    private fun ensureSaltServiceScheme(baseUrl: String) {
        val base = baseUrl.trim().trimEnd('/')
        val isLoopback = base.startsWith("http://127.0.0.1") ||
            base.startsWith("http://localhost") ||
            base.startsWith("http://[::1]") ||
            base.startsWith("http://10.0.2.2")
        // Debug-only dev exception: the operator's own configured dev
        // node over plaintext LAN HTTP. The salt fetch still proves
        // possession of the ephemeral key by signature, so a sniffed
        // JWT alone cannot harvest a salt; release builds never reach
        // this branch.
        val isDevPlaintext = BuildConfig.DEBUG && base == DEV_SALT_BASE_URL
        if (!base.startsWith("https://") && !isLoopback && !isDevPlaintext) {
            throw AuthException(
                "salt service URL must be https (loopback http excepted); " +
                    "refusing to send the JWT in plaintext"
            )
        }
    }

    /**
     * Current chain epoch from the node's `kanari_getStats` (same host
     * as the salt service). Fail-closed: without a readable epoch the
     * session expiry cannot be bounded, so login does not proceed.
     */
    private suspend fun fetchCurrentEpoch(baseUrl: String): Long = withContext(Dispatchers.IO) {
        val base = baseUrl.trim().trimEnd('/')
        val text = try {
            httpPostJsonCapped(
                base,
                """{"jsonrpc":"2.0","method":"kanari_getStats","params":[],"id":1}""",
            )
        } catch (e: AuthException) {
            throw AuthException("cannot fetch current epoch for session expiry: ${e.message}")
        }
        val epoch = try {
            Json.parseToJsonElement(text).jsonObject["result"]?.jsonObject
                ?.get("epoch")?.jsonPrimitive?.longOrNull
        } catch (_: Exception) {
            null
        }
        epoch ?: throw AuthException("node stats response has no epoch")
    }

    /**
     * Fetch (or mint) this account's salt from the salt service. The JWT
     * is proven fresh by its nonce claim, and possession of the session
     * ephemeral secret by signature over
     * `SHA256("kanari-salt-service-v1" || 0x00 || jwt)`. Fail-closed on
     * every error shape; HTTPS required except loopback/emulator.
     */
    private suspend fun fetchServiceSalt(
        baseUrl: String,
        idToken: String,
        ephemeralSecret: ByteArray,
        ephemeralPubkey: ByteArray,
        randomness: ByteArray,
        maxEpoch: Long,
    ): ByteArray {
        val ffi = com.kanari.kanari_crypto.KanariCrypto
        val base = baseUrl.trim().trimEnd('/')
        ensureSaltServiceScheme(base)
        val domain = "kanari-salt-service-v1".toByteArray(Charsets.UTF_8)
        val jwtBytes = idToken.toByteArray(Charsets.UTF_8)
        val preimage = ByteArray(domain.size + 1 + jwtBytes.size)
        domain.copyInto(preimage)
        jwtBytes.copyInto(preimage, domain.size + 1)
        val message = ZkLoginCrypto.sha256(preimage)
        val sig = ffi.zkLoginSignEphemeral(ephemeralSecret, message)
        // JWT is base64url ([A-Za-z0-9._-]) and the rest is hex/number:
        // none of the interpolated values can break out of the JSON.
        val body = buildString {
            append("{\"jwt\":\"").append(idToken)
            append("\",\"ephemeral_pubkey\":\"").append(ZkLoginCrypto.hex(ephemeralPubkey))
            append("\",\"randomness\":\"").append(ZkLoginCrypto.hex(randomness))
            append("\",\"max_epoch\":").append(maxEpoch)
            append(",\"ephemeral_sig\":\"").append(ZkLoginCrypto.hex(sig))
            append("\"}")
        }
        val text = withContext(Dispatchers.IO) {
            httpPostJsonCapped("$base/zklogin/salt", body)
        }
        val saltHex = try {
            Json.parseToJsonElement(text).jsonObject["salt_hex"]?.jsonPrimitive?.content
        } catch (_: Exception) {
            null
        } ?: throw AuthException("salt service response has no salt_hex")
        return try {
            ZkLoginCrypto.unhex(saltHex).also { salt ->
                require(salt.size == 32) { "service salt is not 32 bytes" }
            }
        } catch (_: Exception) {
            throw AuthException("salt service returned a malformed salt")
        }
    }

    /** Capped POST (same streaming guard as [httpGetCapped]). */
    private fun httpPostJsonCapped(url: String, body: String): String {
        val conn = URL(url).openConnection() as HttpURLConnection
        try {
            conn.connectTimeout = 15000
            conn.readTimeout = 30000
            conn.requestMethod = "POST"
            conn.doOutput = true
            conn.setRequestProperty("Content-Type", "application/json")
            val authToken = com.jamesatomc.kanariapp.BuildConfig.KANARI_RPC_AUTH_TOKEN
            if (authToken.isNotEmpty()) {
                conn.setRequestProperty("Authorization", "Bearer $authToken")
            }
            conn.outputStream.use { it.write(body.toByteArray(Charsets.UTF_8)) }
            val code = conn.responseCode
            if (code !in 200..299) {
                throw AuthException("salt service rejected the salt fetch: HTTP $code")
            }
            val declared = conn.getHeaderField("Content-Length")?.toLongOrNull()
            if (declared != null && declared > MAX_HTTP_BYTES) {
                throw AuthException("salt service response too large ($declared bytes)")
            }
            val out = java.io.ByteArrayOutputStream()
            val buf = ByteArray(8192)
            var total = 0
            try {
                while (true) {
                    val n = conn.inputStream.read(buf)
                    if (n < 0) break
                    total += n
                    if (total > MAX_HTTP_BYTES) {
                        throw AuthException("salt service response too large")
                    }
                    out.write(buf, 0, n)
                }
            } catch (e: AuthException) {
                throw e
            } catch (e: java.io.IOException) {
                throw AuthException("salt service request failed: ${e.message}")
            }
            return out.toString("UTF-8")
        } finally {
            conn.disconnect()
        }
    }
}
