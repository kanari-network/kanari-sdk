package com.jamesatomc.kanariapp.wallet.zklogin

import org.junit.Assert.*
import org.junit.Test
import java.math.BigInteger
import java.security.KeyPairGenerator
import java.security.Signature
import java.security.interfaces.RSAPublicKey

class ZkLoginCryptoTest {

    // Cross-language vectors from kanari-crypto (must never drift).
    private val ephPub = ZkLoginCrypto.unhex("c9c14976c337dc491ead1d87c2f4fd471e753f861dbe66a4f239800685d46d2872f605e12adafb432be0a9a302096fcfa428426d353f62e03b9e0179bb3e9d3d666fa5237f4f45a13170c295f45c3a9673bc5b5bd9ff1108791ed5247c1c8549d5bd7e0f06f54e55ff4efd403b3f27662f4b2b639e962b7d100dc50eb12173403639f97fb7945c9f57ba294dc9ac6fb70709fe17b68a09a67413fb6e1d3419af84adbe637752791a60049b85c8078e6c30959f1227476460c35109cc78b6f1c811a52882669104dbecdc739fd950fcde5dba897425e9d2f6a10e4aa0db4eb4bb3a9b2c6085dc007e8f20ccb0901ec61296cd43ecd484b566a69d0837e5182b4113fde2335753b5c4c28390f51246064e7a919b56c44db5976fde4a5be383521936c43d1debd8d7f12c60524aec273d3908a7bb10b5755267fd6513526f20a66bbaee86954733ee14a58c23548f1d6a75e371463c205978d2ccbccdd88cbef5157b71a5de401c6b55e8e6b6acc0353b8e2bd8fe757351e1b67d5b85f80b7e945c90660e779041fc8f411574ba4bfb8b41a2acabcd624c97fbfb78392903179ef1893228ace0f9cd15f2e1b86c7350a038b2b5bcb7d1bee5d64d04b6abaa1f70f732f2ce1a924118837026d8773161537893964b68e08198db22858541b52b64df16f8a303416555b18623d7c47358b2999c1b473f1adf7122bd6d39aa30d43450b45033ef03a99718ffea27f5c9cd880695c921c125be09240973497da9c5eac064b0d85b0fb5edca24c911b7ced29d235b62b745564a8bce2624b3e35a469c2192fcade8c3b073e8985c4374d1b65ccbafbda550b3c172fa5f3d7c855520e635d61de757c4f9aa3075e304f0a75e95630190afa3095ffe64b0fb061a86f983d32ef92e4394b7ed240cf367f40f2f2b44b964b579efadd7640761ff911dac0f3064d18cb547e99d5972bf47860b5fdecd24542bceda928f0fa982d25034fe0908d1faba2fdd2586dfd63b4bc2596dd883de1a7c54bdee932b81a61659505528f25b4c8806db18cee6870eb2579646743e2ee30da27cc1ffaf7e11275b1fede845c1529f556dc68a37e2358cf1cd148ad8f36f928ef938e9d32f8c36601ec1dbb15e45dcfd7c8d81bd2787edb62a2b6cdb20c056ed9ca1f6478dc76a68872d554b943217d90e0dc8678b92959f26cade03a0fa50d741b82847e715fc87ce28557e949c718f18d2c0e97ec9e52a09369823ac724cf46e285a2afdc959a21aa6f02cd43d5fd13af9d31ed3e1ee107939b715b06b336e2221ec49b4d8f03614dcde70417c77d59cd05124584f228c8823cfb985a9507b18bb2d4a9e107ee810cbe838be5c4a892c011786198fd9f69339cb4aba2197bb6db2c29ee1859491e35336d55711cbae7e18a2c42d6b2a3a329c6132890aff8e74b913269646759d29bf6221a3d742bffe72aa02326c445c6b3f2b67ac715d45ac9506247e3ff885853bf0b74881c86351a4ed21509144e53c640d3a1226000ad235477cdc5e107c054a5a56de549877a622f1dbb432a272601318902b81182b118bcb3bb45b292bbcb66d07354873fa993a9ff3baea272611fc05eb20c90828b8f539e163a65f8086671d86ae08950f33b9615d24af77185a34b5916e6c92365ad958c74045b1892c6724324c79800d62ecb62df5de5e47d741419b0389dbaf844841bf71c5885a223c3ed373fd0e865aa331db8e790f1b1ce98486b9c6f9aaba1eecc942aad5890c62c5c9387a1e6b066c4b87bd343c68b7705c205e42f137f98a970a56c60f8145281a7a491c0fbf49856fb4c5ac255fe3ab20a0648414a132fd9a16b1c801671114ae3ffdfd9566fa44b17528bc61aa481afa5987984cb5f95df3a9d6eec6fda134b9cbdfe152003b80f56cefeecb66cef05c9faa1a4e9095ba8c04914e45d6ed5a8b9da886aa79f957ffaa3e1de8bef050e69b6075349d79048bda343cae1e379f9618e6a2b9cc41d00f0bf85cb7663cc6eb6113251d18c6330e5c1af49cbd118e8da8ee63f2e9255b0ab1b657b290574a34e5e864aa7313ed83bc4d4d9c1505318dc3b340fb8970c080d2f4aa1a6890ce7c2b6f5173d13668174d9ebccd099c11023d6b87841619f48b3afb1eea869f46354ee558bdaa5459e03522bff6a493193bd9ff49e78774a5686c2dbdff38fd59f9d2bb3244e35e669d1af30f3345acfa704689715e867257c43f8476df4687a084305a38b765ae23cb704bef35e11da7f6d4aa51e3df07577a5febb919178b7173c5ed70dd024f95380daa7f51d4a50e22850a073922866f8fbe350cbc9db6e192141626f244dbee20b0b34119893d384f1df77df3c113c3caffed6fc2e851147f264532b555aa8ee811c5d9de62177d366d9bfe42f0b3d8e0ba33ec15c6d68d301c88b92c5773c555f7f71f467bff61ccd9356e305297ccda85e625974992634ae87204d460ad6f373cb5dca41a66eca531f745e982da35e527de0383c9aee98755701c2c5e20a8a5ea042d0bdc33ce6de1aa83a048907ee92b04736e0087d0ebc9879b4dc51ba40984644ec19cf97a119afd64d7b656cd7a909332fffe2fa78b13a153d15d06c49bafcbd6cd0e7b5ea77a95bd915124f16e4bab486c5ed07920eb54b192110114869a1328065f45de97df5cc5ee915cca0a7eb347948d8b907ccc915db1134631dee63cb07ec29ba2b8a3653f5bec122372b7c43b9b1a979f49b56748b429f06e4cd6d9f40b9d89779a9ef1f97f8ca3c8fd0fc05a31df9d4cfa21a23a29aba6349c78d451a1ef6ac296d3")
    private val rand32 = ZkLoginCrypto.unhex("0707070707070707070707070707070707070707070707070707070707070707")

    @Test
    fun nonce_matches_rust_vector() {
        assertEquals(
            "00ff1f4f7783920d268e095b16a30e16cd8ff33b865cbf5bac7e30d9f0eedc1e",
            ZkLoginCrypto.computeNonce(ephPub, 1000L, rand32)
        )
    }

    // NOTE: no address-derivation tests here on purpose. The address-salt
    // is random store material (`zkLoginGenerateSalt` FFI, persisted by
    // ZkLoginAuth), covered by the Rust/FFI tests; a JVM helper deriving
    // addresses from arbitrary salts would bypass the salt store, so it
    // does not exist.

    @Test
    fun pkce_matches_rfc7636_vector() {
        assertEquals(
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM",
            ZkLoginCrypto.proofKeyChallenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk")
        )
    }

    @Test
    fun base64url_roundtrip() {
        val raw = ByteArray(64) { it.toByte() }
        assertArrayEquals(raw, ZkLoginCrypto.b64UrlDecode(ZkLoginCrypto.b64UrlEncodeNoPad(raw)))
        assertEquals("Zg", ZkLoginCrypto.b64UrlEncodeNoPad("f".toByteArray()))
    }

    private fun rsaKey(): java.security.KeyPair {
        val gen = KeyPairGenerator.getInstance("RSA")
        gen.initialize(2048)
        return gen.generateKeyPair()
    }

    private fun mintJwt(private: java.security.PrivateKey, kid: String, payload: String): String {
        val header = ZkLoginCrypto.b64UrlEncodeNoPad(
            """{"alg":"RS256","kid":"$kid"}""".toByteArray()
        )
        val body = ZkLoginCrypto.b64UrlEncodeNoPad(payload.toByteArray())
        val signer = Signature.getInstance("SHA256withRSA")
        signer.initSign(private)
        signer.update("$header.$body".toByteArray(Charsets.US_ASCII))
        return "$header.$body." + ZkLoginCrypto.b64UrlEncodeNoPad(signer.sign())
    }

    private fun jwksJson(pub: RSAPublicKey, kid: String): String {
        fun b64(n: BigInteger): String {
            var b = n.toByteArray()
            if (b.isNotEmpty() && b[0] == 0.toByte()) b = b.copyOfRange(1, b.size)
            return ZkLoginCrypto.b64UrlEncodeNoPad(b)
        }
        return """{"keys":[{"kty":"RSA","kid":"$kid","alg":"RS256","n":"${b64(pub.modulus)}","e":"${b64(pub.publicExponent)}"}]}"""
    }

    @Test
    fun jwt_verify_accepts_and_rejects() {
        val kp = rsaKey()
        val pub = kp.public as RSAPublicKey
        val payload =
            """{"iss":"https://accounts.google.com","aud":"cid","sub":"u1","exp":2000000000,"nonce":"n1"}"""
        val jwt = mintJwt(kp.private, "k1", payload)
        val jwks = jwksJson(pub, "k1")

        val claims = ZkLoginCrypto.verifyJwt(jwt, jwks, "https://accounts.google.com", "cid", 1_700_000_000L)
        assertEquals("u1", claims.sub)
        assertEquals("n1", claims.nonce)

        // Wrong audience fails closed.
        try {
            ZkLoginCrypto.verifyJwt(jwt, jwks, "https://accounts.google.com", "other", 1_700_000_000L)
            fail("expected aud mismatch")
        } catch (e: ZkLoginCrypto.JwtError) {
            assertTrue(e.message!!.contains("aud"))
        }
        // Tampered payload fails closed.
        val tampered = jwt.split(".").let { "${it[0]}.${it[1].dropLast(2)}AA.${it[2]}" }
        try {
            ZkLoginCrypto.verifyJwt(tampered, jwks, "https://accounts.google.com", "cid", 1_700_000_000L)
            fail("expected sig failure")
        } catch (e: ZkLoginCrypto.JwtError) {
            assertTrue(e.message!!.contains("signature"))
        }
    }

    @Test
    fun jwt_rejects_future_iat_and_nbf() {
        val kp = rsaKey()
        val pub = kp.public as RSAPublicKey
        val jwks = jwksJson(pub, "k1")
        // iat 61s in the future: clock-integrity violation.
        val futureIat =
            """{"iss":"https://accounts.google.com","aud":"cid","sub":"u1","exp":2000000000,"iat":1700000061}"""
        try {
            ZkLoginCrypto.verifyJwt(
                mintJwt(kp.private, "k1", futureIat),
                jwks,
                "https://accounts.google.com",
                "cid",
                1_700_000_000L
            )
            fail("expected future iat to fail")
        } catch (e: ZkLoginCrypto.JwtError) {
            assertTrue(e.message!!.contains("future"))
        }
        // iat within leeway passes.
        val okIat =
            """{"iss":"https://accounts.google.com","aud":"cid","sub":"u1","exp":2000000000,"iat":1700000060}"""
        assertEquals(
            "u1",
            ZkLoginCrypto.verifyJwt(
                mintJwt(kp.private, "k1", okIat),
                jwks,
                "https://accounts.google.com",
                "cid",
                1_700_000_000L
            ).sub
        )
        // nbf in the future beyond leeway: not yet valid.
        val futureNbf =
            """{"iss":"https://accounts.google.com","aud":"cid","sub":"u1","exp":2000000000,"nbf":1700000061}"""
        try {
            ZkLoginCrypto.verifyJwt(
                mintJwt(kp.private, "k1", futureNbf),
                jwks,
                "https://accounts.google.com",
                "cid",
                1_700_000_000L
            )
            fail("expected future nbf to fail")
        } catch (e: ZkLoginCrypto.JwtError) {
            assertTrue(e.message!!.contains("not yet valid"))
        }
    }
}
