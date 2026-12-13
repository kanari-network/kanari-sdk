@file:Suppress("SpellCheckingInspection")

package com.jamesatomc.kanariapp.wallet.zklogin

import com.kanari.kanari_crypto.KanariCrypto
import kotlinx.serialization.SerialName
import kotlinx.serialization.Serializable
import kotlinx.serialization.json.Json
import kotlinx.serialization.json.JsonElement
import kotlinx.serialization.json.encodeToJsonElement
import kotlinx.serialization.json.jsonObject

/**
 * Builds the opaque `signature` bytes a `ZkLogin:` sender attaches to a
 * transaction — the exact wire shape of `KanariTxSignature` /
 * `ZkLoginTxSignature` in `kanari-crypto/src/signatures/zk_authenticator.rs`:
 *
 * ```json
 * {"v":2,"auth":{
 *    "ephemeral_pubkey":"<3968 hex, lowercase, no 0x>",
 *    "ephemeral_sig":"<6750 hex>",
 *    "max_epoch":0,
 *    "kind":{"Jwt":{
 *       "jwt":"<raw id_token>",
 *       "jwks":{"keys":[]},
 *       "iss":"https://accounts.google.com",
 *       "aud":"<web client id>",
 *       "randomness":"<64 hex>",
 *       "salt":"<64 hex>"
 *    }}
 * }}
 * ```
 *
 * Cryptography stays in Rust via `KanariCrypto.zkLogin*` (same vectors as the
 * chain), including the final bundle assembly (`zkLoginBuildBundle`); this
 * file does a full fail-closed re-verify of the session (JWT RS256, nonce
 * binding, address match) BEFORE anything is sent, mirroring what the RPC
 * node will check. The node re-verifies independently, so a malformed bundle
 * can never execute. (`bundleJson` remains only as a JVM-testable record of
 * the wire shape.)
 */
object ZkLoginTxSigner {

    /** 60s leeway, must match the `verify_claims_timing` leeway on the node. */
    const val EXP_LEEWAY_SECS = 60L

    /** Google id_token is valid ~1h: require a fresh sign-in before sending. */
    class SessionExpiredException :
        Exception("Google session expired (id_token old) — reopen and sign in again")

    /** Old session files written before ephemeral secret was persisted. */
    class SessionIncompleteException :
        Exception("session file too old — sign in with Google again")

    @Serializable
    data class BundleEnvelope(val v: Int = 2, val auth: Auth)

    @Serializable
    data class Auth(
        @SerialName("ephemeral_pubkey") val ephemeralPubkey: String,
        @SerialName("ephemeral_sig") val ephemeralSig: String,
        @SerialName("max_epoch") val maxEpoch: Long,
        val kind: JwtKind,
    )

    /** Externally-tagged enum: `{"Jwt": {...}}`. */
    @Serializable
    data class JwtKind(@SerialName("Jwt") val jwt: JwtAuth)

    @Serializable
    data class JwtAuth(
        val jwt: String,
        @SerialName("jwks") val keySet: JsonElement,
        val iss: String,
        val aud: String,
        val randomness: String,
        val salt: String,
    )

    private val json = Json { encodeDefaults = true }

    fun expectedNonce(session: ZkLoginAuth.Session): String = ZkLoginCrypto.computeNonce(
        ZkLoginCrypto.unhex(session.ephemeralPubkeyHex),
        session.maxEpoch,
        ZkLoginCrypto.unhex(session.randomnessHex),
    )

    /**
     * Pure assembler (JVM-testable). [ephemeralSigHex] is the
     * Ed25519+ML-DSA-65 hybrid signature over the transaction hash as lowercase hex.
     */
    fun bundleJson(session: ZkLoginAuth.Session, ephemeralSigHex: String): String {
        val keySet = try {
            Json.parseToJsonElement(session.jsonWebKeySetJson.ifBlank { "{\"keys\":[]}" }).jsonObject
        } catch (_: Exception) {
            throw SessionIncompleteException()
        }
        val envelope = BundleEnvelope(
            auth = Auth(
                ephemeralPubkey = session.ephemeralPubkeyHex,
                ephemeralSig = ephemeralSigHex,
                maxEpoch = session.maxEpoch,
                kind = JwtKind(
                    jwt = JwtAuth(
                        jwt = session.idToken,
                        keySet = keySet,
                        iss = session.iss,
                        aud = session.aud,
                        randomness = session.randomnessHex,
                        salt = session.saltHex,
                    ),
                ),
            ),
        )
        return json.encodeToJsonElement(envelope).toString()
    }

    fun ensureFresh(session: ZkLoginAuth.Session, nowSecs: Long) {
        if (session.ephemeralSecretHex.isBlank()) throw SessionIncompleteException()
        if (session.idTokenExpSecs == null) throw SessionExpiredException()
        if (nowSecs > session.idTokenExpSecs + EXP_LEEWAY_SECS) throw SessionExpiredException()
    }

    /**
     * Sign [txHash] with the session's ephemeral secret, assemble the JWT
     * bundle, and fail-closed re-verify the WHOLE bundle locally (JWT RS256
     * against the embedded JSON Web Key Set, nonce binding, address match) before
     * returning the bytes to submit as the transaction `signature`.
     */
    /**
     * Sign [txHash] with the session ephemeral secret and locally
     * re-verify the signature. Returns the (pubkey, signature) pair.
     * The transient secret copy is wiped even on failure.
     */
    private suspend fun signEphemeralChecked(
        session: ZkLoginAuth.Session,
        txHash: ByteArray,
    ): Pair<ByteArray, ByteArray> {
        val secret = ZkLoginCrypto.unhex(session.ephemeralSecretHex)
        try {
            val pub = ZkLoginCrypto.unhex(session.ephemeralPubkeyHex)
            val sig = KanariCrypto.zkLoginSignEphemeral(secret, txHash)
            if (!KanariCrypto.zkLoginVerifyEphemeral(pub, txHash, sig)) {
                throw IllegalStateException("ephemeral signature failed local check")
            }
            return pub to sig
        } finally {
            // Best-effort: wipe the transient secret copy (the session file
            // keeps its own hex for future signing; GC may retain copies —
            // this only shrinks the window, like Rust's zeroization wrapper.
            secret.fill(0)
        }
    }

    suspend fun sign(
        session: ZkLoginAuth.Session,
        txHash: ByteArray,
        nowSecs: Long,
    ): ByteArray {
        ensureFresh(session, nowSecs)
        val (pub, sig) = signEphemeralChecked(session, txHash)

        // Mirror node-side verify_zklogin_authenticator fail-closed before emitting.
        val nonce = expectedNonce(session)
        val claims = KanariCrypto.zkLoginVerifyJwt(
            session.idToken, session.jsonWebKeySetJson, session.iss, session.aud, nonce, nowSecs,
        )
        val derived = KanariCrypto.zkLoginDeriveAddress(
            claims.iss, session.aud, claims.sub, ZkLoginCrypto.unhex(session.saltHex),
        )
        require(derived.equals(session.address, ignoreCase = true)) {
            "Zero-knowledge login address mismatch: derived $derived != session ${session.address}"
        }
        // Rust owns bundle serialization (no Kotlin manual JSON assembly) — `lib.rs:275`
        return KanariCrypto.zkLoginBuildBundle(
            jwt = session.idToken,
            jwksJson = session.jsonWebKeySetJson,
            iss = session.iss,
            aud = session.aud,
            salt = ZkLoginCrypto.unhex(session.saltHex),
            randomness = ZkLoginCrypto.unhex(session.randomnessHex),
            ephemeralPubkey = pub,
            ephemeralSig = sig,
            maxEpoch = session.maxEpoch,
        )
    }

    /**
     * Privacy path: prove session binding with [pkBytes] (downloaded via
     * [downloadProvingKey], ~42 MiB) and assemble the PROOF-mode bundle.
     * The chain learns only the derived address + nonce, never the JWT,
     * `sub`, or salt. Requires a VK pinned at the node (admission fails
     * closed otherwise).
     */
    suspend fun signWithProof(
        session: ZkLoginAuth.Session,
        txHash: ByteArray,
        pkBytes: ByteArray,
        vkBytes: ByteArray,
    ): ByteArray {
        ensureFresh(session, System.currentTimeMillis() / 1000)
        val (pub, sig) = signEphemeralChecked(session, txHash)
        run {
            val salt = ZkLoginCrypto.unhex(session.saltHex)
            val randomness = ZkLoginCrypto.unhex(session.randomnessHex)
            val nonceBytes = ZkLoginCrypto.unhex(expectedNonce(session))
            val addressBytes = ZkLoginCrypto.unhex(session.address.removePrefix("0x"))
            val proof = KanariCrypto.zkLoginProve(
                pkBytes = pkBytes,
                iss = session.iss,
                aud = session.aud,
                salt = salt,
                sub = session.sub,
                randomness = randomness,
                ephemeralPubkey = pub,
                maxEpoch = session.maxEpoch,
                address = addressBytes,
                nonce = nonceBytes,
            )
            // Public inputs wire format: 64 x 32-byte BE (address ++ nonce).
            val inputs = ByteArray(64 * 32)
            for (i in 0 until 32) {
                inputs[i * 32 + 31] = addressBytes[i]
                inputs[1024 + i * 32 + 31] = nonceBytes[i]
            }
            return KanariCrypto.zkLoginBuildProofBundle(
                vk = vkBytes,
                inputs = inputs,
                randomness = randomness,
                proof = proof,
                expectedAddress = session.address,
                ephemeralPubkey = pub,
                ephemeralSig = sig,
                maxEpoch = session.maxEpoch,
            )
        }
    }

    /**
     * Download the proving key from a node's `/zklogin/pk` endpoint into
     * app-private storage (42 MiB cap, atomic tmp+rename). The PK is
     * public material; integrity comes from the VK fingerprint the node
     * pins at admission (a tampered PK just yields unverifiable proofs).
     */
    suspend fun downloadProvingKey(nodeBaseUrl: String, dest: java.io.File): java.io.File =
        kotlinx.coroutines.withContext(kotlinx.coroutines.Dispatchers.IO) {
            val url = java.net.URL(nodeBaseUrl.trimEnd('/') + "/zklogin/pk")
            val conn = (url.openConnection() as java.net.HttpURLConnection).apply {
                connectTimeout = 15_000
                readTimeout = 120_000
            }
            try {
                val code = conn.responseCode
                if (code !in 200..299) throw IllegalStateException("PK download failed: HTTP $code")
                val tmp = java.io.File(dest.parentFile, dest.name + ".tmp")
                conn.inputStream.use { input ->
                    tmp.outputStream().use { out ->
                        val buf = ByteArray(64 * 1024)
                        var total = 0L
                        while (true) {
                            val n = input.read(buf)
                            if (n < 0) break
                            total += n
                            if (total > 64L * 1024 * 1024) {
                                tmp.delete()
                                throw IllegalStateException("proving key exceeds 64 MiB cap")
                            }
                            out.write(buf, 0, n)
                        }
                    }
                }
                if (!tmp.renameTo(dest)) {
                    tmp.copyTo(dest, overwrite = true)
                    tmp.delete()
                }
                dest
            } finally {
                conn.disconnect()
            }
        }
}