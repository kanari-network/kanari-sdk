
<a name="0x2_groth16"></a>

# Module `0x2::groth16`

BN254 Groth16 proof verification.

<code>verify_groth16_proof</code> is the single Move entry point for Groth16
verification: length guards abort <code><a href="groth16.md#0x2_groth16_E_INVALID_PROOF">E_INVALID_PROOF</a></code> before any
pairing work, then the native checks the serialized proof against
the serialized verifying key and public inputs. Callers that need a
trust root must pin the VK themselves (see
<code>kanari_system::zklogin::verify_pinned_proof</code>, which delegates here
after its pin check): an unpinned verifier accepts proofs from any
setup, including locally generated toxic-waste ones.


-  [Constants](#@Constants_0)
-  [Function `max_vk_bytes`](#0x2_groth16_max_vk_bytes)
-  [Function `max_proof_bytes`](#0x2_groth16_max_proof_bytes)
-  [Function `max_inputs_bytes`](#0x2_groth16_max_inputs_bytes)
-  [Function `verify_groth16_proof`](#0x2_groth16_verify_groth16_proof)
-  [Function `native_verify_groth16_proof`](#0x2_groth16_native_verify_groth16_proof)


<pre><code></code></pre>



<a name="@Constants_0"></a>

## Constants


<a name="0x2_groth16_E_INVALID_PROOF"></a>

Verifying key or proof malformed (length guards here or in the native).


<pre><code><b>const</b> <a href="groth16.md#0x2_groth16_E_INVALID_PROOF">E_INVALID_PROOF</a>: u64 = 1;
</code></pre>



<a name="0x2_groth16_MAX_INPUTS_BYTES"></a>

64 public inputs x 32-byte big-endian field elements.


<pre><code><b>const</b> <a href="groth16.md#0x2_groth16_MAX_INPUTS_BYTES">MAX_INPUTS_BYTES</a>: u64 = 2048;
</code></pre>



<a name="0x2_groth16_MAX_PROOF_BYTES"></a>



<pre><code><b>const</b> <a href="groth16.md#0x2_groth16_MAX_PROOF_BYTES">MAX_PROOF_BYTES</a>: u64 = 1024;
</code></pre>



<a name="0x2_groth16_MAX_VK_BYTES"></a>



<pre><code><b>const</b> <a href="groth16.md#0x2_groth16_MAX_VK_BYTES">MAX_VK_BYTES</a>: u64 = 32768;
</code></pre>



<a name="0x2_groth16_max_vk_bytes"></a>

## Function `max_vk_bytes`

Returns the maximum verifying-key size accepted here.


<pre><code><b>public</b> <b>fun</b> <a href="groth16.md#0x2_groth16_max_vk_bytes">max_vk_bytes</a>(): u64
</code></pre>



<details>
<summary>Implementation</summary>


<pre><code><b>public</b> <b>fun</b> <a href="groth16.md#0x2_groth16_max_vk_bytes">max_vk_bytes</a>(): u64 {
    <a href="groth16.md#0x2_groth16_MAX_VK_BYTES">MAX_VK_BYTES</a>
}
</code></pre>



</details>

<a name="0x2_groth16_max_proof_bytes"></a>

## Function `max_proof_bytes`

Returns the maximum serialized proof size accepted here.


<pre><code><b>public</b> <b>fun</b> <a href="groth16.md#0x2_groth16_max_proof_bytes">max_proof_bytes</a>(): u64
</code></pre>



<details>
<summary>Implementation</summary>


<pre><code><b>public</b> <b>fun</b> <a href="groth16.md#0x2_groth16_max_proof_bytes">max_proof_bytes</a>(): u64 {
    <a href="groth16.md#0x2_groth16_MAX_PROOF_BYTES">MAX_PROOF_BYTES</a>
}
</code></pre>



</details>

<a name="0x2_groth16_max_inputs_bytes"></a>

## Function `max_inputs_bytes`

Returns the maximum public-inputs size accepted here.


<pre><code><b>public</b> <b>fun</b> <a href="groth16.md#0x2_groth16_max_inputs_bytes">max_inputs_bytes</a>(): u64
</code></pre>



<details>
<summary>Implementation</summary>


<pre><code><b>public</b> <b>fun</b> <a href="groth16.md#0x2_groth16_max_inputs_bytes">max_inputs_bytes</a>(): u64 {
    <a href="groth16.md#0x2_groth16_MAX_INPUTS_BYTES">MAX_INPUTS_BYTES</a>
}
</code></pre>



</details>

<a name="0x2_groth16_verify_groth16_proof"></a>

## Function `verify_groth16_proof`

Verify a BN254 Groth16 proof (non-aborting on well-formed input:
<code><b>false</b></code> for a well-formed but unsatisfying proof; aborts
<code><a href="groth16.md#0x2_groth16_E_INVALID_PROOF">E_INVALID_PROOF</a></code> on empty/oversized key, inputs, or proof).

Argument order is (vk, inputs, proof): the native pops <code>proof</code>,
then <code>inputs</code>, then <code>vk</code> off the call stack, so the first
declared parameter binds to the verifying key.


<pre><code><b>public</b> <b>fun</b> <a href="groth16.md#0x2_groth16_verify_groth16_proof">verify_groth16_proof</a>(vk_bytes: &<a href="dependencies/move-stdlib/vector.md#0x1_vector">vector</a>&lt;u8&gt;, public_inputs_bytes: &<a href="dependencies/move-stdlib/vector.md#0x1_vector">vector</a>&lt;u8&gt;, proof_bytes: &<a href="dependencies/move-stdlib/vector.md#0x1_vector">vector</a>&lt;u8&gt;): bool
</code></pre>



<details>
<summary>Implementation</summary>


<pre><code><b>public</b> <b>fun</b> <a href="groth16.md#0x2_groth16_verify_groth16_proof">verify_groth16_proof</a>(
    vk_bytes: &<a href="dependencies/move-stdlib/vector.md#0x1_vector">vector</a>&lt;u8&gt;,
    public_inputs_bytes: &<a href="dependencies/move-stdlib/vector.md#0x1_vector">vector</a>&lt;u8&gt;,
    proof_bytes: &<a href="dependencies/move-stdlib/vector.md#0x1_vector">vector</a>&lt;u8&gt;
): bool {
    <b>assert</b>!(
        <a href="dependencies/move-stdlib/vector.md#0x1_vector_length">vector::length</a>(vk_bytes) &gt; 0 && <a href="dependencies/move-stdlib/vector.md#0x1_vector_length">vector::length</a>(vk_bytes) &lt;= <a href="groth16.md#0x2_groth16_MAX_VK_BYTES">MAX_VK_BYTES</a>,
        <a href="groth16.md#0x2_groth16_E_INVALID_PROOF">E_INVALID_PROOF</a>
    );
    <b>assert</b>!(
        <a href="dependencies/move-stdlib/vector.md#0x1_vector_length">vector::length</a>(proof_bytes) &gt; 0 && <a href="dependencies/move-stdlib/vector.md#0x1_vector_length">vector::length</a>(proof_bytes) &lt;= <a href="groth16.md#0x2_groth16_MAX_PROOF_BYTES">MAX_PROOF_BYTES</a>,
        <a href="groth16.md#0x2_groth16_E_INVALID_PROOF">E_INVALID_PROOF</a>
    );
    <b>assert</b>!(
        <a href="dependencies/move-stdlib/vector.md#0x1_vector_length">vector::length</a>(public_inputs_bytes) &gt; 0
            && <a href="dependencies/move-stdlib/vector.md#0x1_vector_length">vector::length</a>(public_inputs_bytes) &lt;= <a href="groth16.md#0x2_groth16_MAX_INPUTS_BYTES">MAX_INPUTS_BYTES</a>,
        <a href="groth16.md#0x2_groth16_E_INVALID_PROOF">E_INVALID_PROOF</a>
    );
    <a href="groth16.md#0x2_groth16_native_verify_groth16_proof">native_verify_groth16_proof</a>(vk_bytes, public_inputs_bytes, proof_bytes)
}
</code></pre>



</details>

<a name="0x2_groth16_native_verify_groth16_proof"></a>

## Function `native_verify_groth16_proof`



<pre><code><b>fun</b> <a href="groth16.md#0x2_groth16_native_verify_groth16_proof">native_verify_groth16_proof</a>(vk_bytes: &<a href="dependencies/move-stdlib/vector.md#0x1_vector">vector</a>&lt;u8&gt;, public_inputs_bytes: &<a href="dependencies/move-stdlib/vector.md#0x1_vector">vector</a>&lt;u8&gt;, proof_bytes: &<a href="dependencies/move-stdlib/vector.md#0x1_vector">vector</a>&lt;u8&gt;): bool
</code></pre>



<details>
<summary>Implementation</summary>


<pre><code><b>native</b> <b>fun</b> <a href="groth16.md#0x2_groth16_native_verify_groth16_proof">native_verify_groth16_proof</a>(
    vk_bytes: &<a href="dependencies/move-stdlib/vector.md#0x1_vector">vector</a>&lt;u8&gt;,
    public_inputs_bytes: &<a href="dependencies/move-stdlib/vector.md#0x1_vector">vector</a>&lt;u8&gt;,
    proof_bytes: &<a href="dependencies/move-stdlib/vector.md#0x1_vector">vector</a>&lt;u8&gt;
): bool;
</code></pre>



</details>


[//]: # ("File containing references which can be used from documentation")

[Move Language]: https://github.com/move-language/move
[Kanari]: https://github.com/kanari-network/kanari-sdk
[Move Book]: https://move-language.github.io/move/
[Transfer Module]: transfer.md
