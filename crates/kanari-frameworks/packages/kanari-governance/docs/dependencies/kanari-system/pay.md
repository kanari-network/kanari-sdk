
<a name="0x2_pay"></a>

# Module `0x2::pay`



-  [Constants](#@Constants_0)
-  [Function `keep`](#0x2_pay_keep)
-  [Function `split`](#0x2_pay_split)
-  [Function `split_vec`](#0x2_pay_split_vec)
-  [Function `split_and_transfer`](#0x2_pay_split_and_transfer)
-  [Function `split_and_transfer_checked`](#0x2_pay_split_and_transfer_checked)
-  [Function `divide_and_keep`](#0x2_pay_divide_and_keep)
-  [Function `join`](#0x2_pay_join)
-  [Function `join_vec`](#0x2_pay_join_vec)
-  [Function `join_vec_and_transfer`](#0x2_pay_join_vec_and_transfer)
-  [Function `join_vec_and_pay`](#0x2_pay_join_vec_and_pay)
-  [Function `join_vec_and_transfer_checked`](#0x2_pay_join_vec_and_transfer_checked)


<pre><code><b>use</b> <a href="../../dependencies/kanari-system/coin.md#0x2_coin">0x2::coin</a>;
<b>use</b> <a href="../../dependencies/kanari-system/deny_list.md#0x2_deny_list">0x2::deny_list</a>;
<b>use</b> <a href="../../dependencies/kanari-system/object.md#0x2_object">0x2::object</a>;
<b>use</b> <a href="../../dependencies/kanari-system/transfer.md#0x2_transfer">0x2::transfer</a>;
<b>use</b> <a href="../../dependencies/kanari-system/tx_context.md#0x2_tx_context">0x2::tx_context</a>;
</code></pre>



<a name="@Constants_0"></a>

## Constants


<a name="0x2_pay_EZERO_AMOUNT"></a>

Amount specified must be greater than zero.


<pre><code><b>const</b> <a href="../../dependencies/kanari-system/pay.md#0x2_pay_EZERO_AMOUNT">EZERO_AMOUNT</a>: u64 = 4;
</code></pre>



<a name="0x2_pay_EDENIED"></a>

Recipient is on the deny list.


<pre><code><b>const</b> <a href="../../dependencies/kanari-system/pay.md#0x2_pay_EDENIED">EDENIED</a>: u64 = 1;
</code></pre>



<a name="0x2_pay_EDIVISION_BY_ZERO"></a>

Division by zero is not allowed.


<pre><code><b>const</b> <a href="../../dependencies/kanari-system/pay.md#0x2_pay_EDIVISION_BY_ZERO">EDIVISION_BY_ZERO</a>: u64 = 5;
</code></pre>



<a name="0x2_pay_ENoCoins"></a>

For when empty vector is supplied into join function.


<pre><code><b>const</b> <a href="../../dependencies/kanari-system/pay.md#0x2_pay_ENoCoins">ENoCoins</a>: u64 = 0;
</code></pre>



<a name="0x2_pay_ESELF_PAY"></a>

Sending to the sender themselves: use <code>keep</code>/<code>split</code> instead.


<pre><code><b>const</b> <a href="../../dependencies/kanari-system/pay.md#0x2_pay_ESELF_PAY">ESELF_PAY</a>: u64 = 3;
</code></pre>



<a name="0x2_pay_ETOO_MANY_COINS"></a>

Vector fan-out exceeds <code><a href="../../dependencies/kanari-system/coin.md#0x2_coin_max_split_parts">coin::max_split_parts</a></code>.


<pre><code><b>const</b> <a href="../../dependencies/kanari-system/pay.md#0x2_pay_ETOO_MANY_COINS">ETOO_MANY_COINS</a>: u64 = 2;
</code></pre>



<a name="0x2_pay_keep"></a>

## Function `keep`

Transfer <code>c</code> to the sender of the current transaction


<pre><code><b>public</b> <b>fun</b> <a href="../../dependencies/kanari-system/pay.md#0x2_pay_keep">keep</a>&lt;T&gt;(c: <a href="../../dependencies/kanari-system/coin.md#0x2_coin_Coin">coin::Coin</a>&lt;T&gt;, ctx: &<a href="../../dependencies/kanari-system/tx_context.md#0x2_tx_context_TxContext">tx_context::TxContext</a>)
</code></pre>



<details>
<summary>Implementation</summary>


<pre><code><b>public</b> <b>fun</b> <a href="../../dependencies/kanari-system/pay.md#0x2_pay_keep">keep</a>&lt;T&gt;(c: Coin&lt;T&gt;, ctx: &TxContext) {
    <a href="../../dependencies/kanari-system/transfer.md#0x2_transfer_public_transfer">transfer::public_transfer</a>(c, <a href="../../dependencies/kanari-system/tx_context.md#0x2_tx_context_sender">tx_context::sender</a>(ctx))
}
</code></pre>



</details>

<a name="0x2_pay_split"></a>

## Function `split`

Split coin <code>self</code> to two coins, one with balance <code>split_amount</code>,
and the remaining balance is left is <code>self</code>.


<pre><code><b>public</b> entry <b>fun</b> <a href="../../dependencies/kanari-system/pay.md#0x2_pay_split">split</a>&lt;T&gt;(self: &<b>mut</b> <a href="../../dependencies/kanari-system/coin.md#0x2_coin_Coin">coin::Coin</a>&lt;T&gt;, split_amount: u64, ctx: &<b>mut</b> <a href="../../dependencies/kanari-system/tx_context.md#0x2_tx_context_TxContext">tx_context::TxContext</a>)
</code></pre>



<details>
<summary>Implementation</summary>


<pre><code><b>public</b> entry <b>fun</b> <a href="../../dependencies/kanari-system/pay.md#0x2_pay_split">split</a>&lt;T&gt;(
    self: &<b>mut</b> Coin&lt;T&gt;,
    split_amount: u64,
    ctx: &<b>mut</b> TxContext
) {
    <b>assert</b>!(split_amount &gt; 0, <a href="../../dependencies/kanari-system/pay.md#0x2_pay_EZERO_AMOUNT">EZERO_AMOUNT</a>);
    <a href="../../dependencies/kanari-system/pay.md#0x2_pay_keep">keep</a>(<a href="../../dependencies/kanari-system/coin.md#0x2_coin_split">coin::split</a>(self, split_amount, ctx), ctx)
}
</code></pre>



</details>

<a name="0x2_pay_split_vec"></a>

## Function `split_vec`

Split coin <code>self</code> into multiple coins, each with balance specified
in <code>split_amounts</code>. Remaining balance is left in <code>self</code>.


<pre><code><b>public</b> entry <b>fun</b> <a href="../../dependencies/kanari-system/pay.md#0x2_pay_split_vec">split_vec</a>&lt;T&gt;(self: &<b>mut</b> <a href="../../dependencies/kanari-system/coin.md#0x2_coin_Coin">coin::Coin</a>&lt;T&gt;, split_amounts: <a href="../../dependencies/move-stdlib/vector.md#0x1_vector">vector</a>&lt;u64&gt;, ctx: &<b>mut</b> <a href="../../dependencies/kanari-system/tx_context.md#0x2_tx_context_TxContext">tx_context::TxContext</a>)
</code></pre>



<details>
<summary>Implementation</summary>


<pre><code><b>public</b> entry <b>fun</b> <a href="../../dependencies/kanari-system/pay.md#0x2_pay_split_vec">split_vec</a>&lt;T&gt;(
    self: &<b>mut</b> Coin&lt;T&gt;,
    split_amounts: <a href="../../dependencies/move-stdlib/vector.md#0x1_vector">vector</a>&lt;u64&gt;,
    ctx: &<b>mut</b> TxContext
) {
    <b>assert</b>!(
        <a href="../../dependencies/move-stdlib/vector.md#0x1_vector_length">vector::length</a>(&split_amounts) &lt;= <a href="../../dependencies/kanari-system/coin.md#0x2_coin_max_split_parts">coin::max_split_parts</a>(),
        <a href="../../dependencies/kanari-system/pay.md#0x2_pay_ETOO_MANY_COINS">ETOO_MANY_COINS</a>
    );
    <b>let</b> (i, len) = (0, <a href="../../dependencies/move-stdlib/vector.md#0x1_vector_length">vector::length</a>(&split_amounts));
    <b>while</b> (i &lt; len) {
        <a href="../../dependencies/kanari-system/pay.md#0x2_pay_split">split</a>(self, *<a href="../../dependencies/move-stdlib/vector.md#0x1_vector_borrow">vector::borrow</a>(&split_amounts, i), ctx);
        i = i + 1;
    };
}
</code></pre>



</details>

<a name="0x2_pay_split_and_transfer"></a>

## Function `split_and_transfer`

Send <code>amount</code> units of <code>c</code> to <code>recipient</code>
Aborts <code><a href="../../dependencies/kanari-system/pay.md#0x2_pay_ESELF_PAY">ESELF_PAY</a></code> when <code>recipient</code> is the transaction sender; keep
the coin with <code>keep</code>/<code>split</code> instead. Aborts <code><a href="../../dependencies/kanari-system/pay.md#0x2_pay_EZERO_AMOUNT">EZERO_AMOUNT</a></code> if <code>amount</code> is 0.


<pre><code><b>public</b> entry <b>fun</b> <a href="../../dependencies/kanari-system/pay.md#0x2_pay_split_and_transfer">split_and_transfer</a>&lt;T&gt;(c: &<b>mut</b> <a href="../../dependencies/kanari-system/coin.md#0x2_coin_Coin">coin::Coin</a>&lt;T&gt;, amount: u64, recipient: <b>address</b>, ctx: &<b>mut</b> <a href="../../dependencies/kanari-system/tx_context.md#0x2_tx_context_TxContext">tx_context::TxContext</a>)
</code></pre>



<details>
<summary>Implementation</summary>


<pre><code><b>public</b> entry <b>fun</b> <a href="../../dependencies/kanari-system/pay.md#0x2_pay_split_and_transfer">split_and_transfer</a>&lt;T&gt;(
    c: &<b>mut</b> Coin&lt;T&gt;,
    amount: u64,
    recipient: <b>address</b>,
    ctx: &<b>mut</b> TxContext
) {
    <b>assert</b>!(amount &gt; 0, <a href="../../dependencies/kanari-system/pay.md#0x2_pay_EZERO_AMOUNT">EZERO_AMOUNT</a>);
    <b>assert</b>!(recipient != <a href="../../dependencies/kanari-system/tx_context.md#0x2_tx_context_sender">tx_context::sender</a>(ctx), <a href="../../dependencies/kanari-system/pay.md#0x2_pay_ESELF_PAY">ESELF_PAY</a>);
    <a href="../../dependencies/kanari-system/transfer.md#0x2_transfer_public_transfer">transfer::public_transfer</a>(<a href="../../dependencies/kanari-system/coin.md#0x2_coin_split">coin::split</a>(c, amount, ctx), recipient)
}
</code></pre>



</details>

<a name="0x2_pay_split_and_transfer_checked"></a>

## Function `split_and_transfer_checked`

Regulated send: like <code>split_and_transfer</code>, but aborts <code><a href="../../dependencies/kanari-system/pay.md#0x2_pay_EDENIED">EDENIED</a></code> when
either end of the transfer is on the shared deny list for the coin
type (Sui's list restricts both sending and receiving, so a denied
address cannot drain its balance through this path either), or when
the type is paused. Plain <code>split_and_transfer</code> deliberately skips the
check (permissionless coin path).


<pre><code><b>public</b> entry <b>fun</b> <a href="../../dependencies/kanari-system/pay.md#0x2_pay_split_and_transfer_checked">split_and_transfer_checked</a>&lt;T&gt;(c: &<b>mut</b> <a href="../../dependencies/kanari-system/coin.md#0x2_coin_Coin">coin::Coin</a>&lt;T&gt;, amount: u64, recipient: <b>address</b>, deny: &<a href="../../dependencies/kanari-system/deny_list.md#0x2_deny_list_DenyList">deny_list::DenyList</a>, ctx: &<b>mut</b> <a href="../../dependencies/kanari-system/tx_context.md#0x2_tx_context_TxContext">tx_context::TxContext</a>)
</code></pre>



<details>
<summary>Implementation</summary>


<pre><code><b>public</b> entry <b>fun</b> <a href="../../dependencies/kanari-system/pay.md#0x2_pay_split_and_transfer_checked">split_and_transfer_checked</a>&lt;T&gt;(
    c: &<b>mut</b> Coin&lt;T&gt;,
    amount: u64,
    recipient: <b>address</b>,
    deny: &DenyList,
    ctx: &<b>mut</b> TxContext
) {
    <b>assert</b>!(!<a href="../../dependencies/kanari-system/coin.md#0x2_coin_deny_list_contains">coin::deny_list_contains</a>&lt;T&gt;(deny, <a href="../../dependencies/kanari-system/tx_context.md#0x2_tx_context_sender">tx_context::sender</a>(ctx)), <a href="../../dependencies/kanari-system/pay.md#0x2_pay_EDENIED">EDENIED</a>);
    <b>assert</b>!(!<a href="../../dependencies/kanari-system/coin.md#0x2_coin_deny_list_contains">coin::deny_list_contains</a>&lt;T&gt;(deny, recipient), <a href="../../dependencies/kanari-system/pay.md#0x2_pay_EDENIED">EDENIED</a>);
    <b>assert</b>!(!<a href="../../dependencies/kanari-system/coin.md#0x2_coin_deny_list_paused">coin::deny_list_paused</a>&lt;T&gt;(deny), <a href="../../dependencies/kanari-system/pay.md#0x2_pay_EDENIED">EDENIED</a>);
    <a href="../../dependencies/kanari-system/pay.md#0x2_pay_split_and_transfer">split_and_transfer</a>(c, amount, recipient, ctx)
}
</code></pre>



</details>

<a name="0x2_pay_divide_and_keep"></a>

## Function `divide_and_keep`

Divide coin <code>self</code> into <code>n</code> coins with equal balances. If the balance is
not evenly divisible by <code>n</code>, the remainder is left in <code>self</code>.


<pre><code><b>public</b> entry <b>fun</b> <a href="../../dependencies/kanari-system/pay.md#0x2_pay_divide_and_keep">divide_and_keep</a>&lt;T&gt;(self: &<b>mut</b> <a href="../../dependencies/kanari-system/coin.md#0x2_coin_Coin">coin::Coin</a>&lt;T&gt;, n: u64, ctx: &<b>mut</b> <a href="../../dependencies/kanari-system/tx_context.md#0x2_tx_context_TxContext">tx_context::TxContext</a>)
</code></pre>



<details>
<summary>Implementation</summary>


<pre><code><b>public</b> entry <b>fun</b> <a href="../../dependencies/kanari-system/pay.md#0x2_pay_divide_and_keep">divide_and_keep</a>&lt;T&gt;(
    self: &<b>mut</b> Coin&lt;T&gt;,
    n: u64,
    ctx: &<b>mut</b> TxContext
) {
    <b>assert</b>!(n &gt; 0, <a href="../../dependencies/kanari-system/pay.md#0x2_pay_EDIVISION_BY_ZERO">EDIVISION_BY_ZERO</a>);
    <b>let</b> vec: <a href="../../dependencies/move-stdlib/vector.md#0x1_vector">vector</a>&lt;Coin&lt;T&gt;&gt; = <a href="../../dependencies/kanari-system/coin.md#0x2_coin_divide_into_n">coin::divide_into_n</a>(self, n, ctx);
    <b>let</b> (i, len) = (0, <a href="../../dependencies/move-stdlib/vector.md#0x1_vector_length">vector::length</a>(&vec));
    <b>while</b> (i &lt; len) {
        <a href="../../dependencies/kanari-system/transfer.md#0x2_transfer_public_transfer">transfer::public_transfer</a>(
            <a href="../../dependencies/move-stdlib/vector.md#0x1_vector_pop_back">vector::pop_back</a>(&<b>mut</b> vec),
            <a href="../../dependencies/kanari-system/tx_context.md#0x2_tx_context_sender">tx_context::sender</a>(ctx)
        );
        i = i + 1;
    };
    <a href="../../dependencies/move-stdlib/vector.md#0x1_vector_destroy_empty">vector::destroy_empty</a>(vec);
}
</code></pre>



</details>

<a name="0x2_pay_join"></a>

## Function `join`

Join <code><a href="../../dependencies/kanari-system/coin.md#0x2_coin">coin</a></code> into <code>self</code>. Re-exports <code><a href="../../dependencies/kanari-system/coin.md#0x2_coin_join">coin::join</a></code> function.


<pre><code><b>public</b> entry <b>fun</b> <a href="../../dependencies/kanari-system/pay.md#0x2_pay_join">join</a>&lt;T&gt;(self: &<b>mut</b> <a href="../../dependencies/kanari-system/coin.md#0x2_coin_Coin">coin::Coin</a>&lt;T&gt;, <a href="../../dependencies/kanari-system/coin.md#0x2_coin">coin</a>: <a href="../../dependencies/kanari-system/coin.md#0x2_coin_Coin">coin::Coin</a>&lt;T&gt;, _ctx: &<b>mut</b> <a href="../../dependencies/kanari-system/tx_context.md#0x2_tx_context_TxContext">tx_context::TxContext</a>)
</code></pre>



<details>
<summary>Implementation</summary>


<pre><code><b>public</b> entry <b>fun</b> <a href="../../dependencies/kanari-system/pay.md#0x2_pay_join">join</a>&lt;T&gt;(
    self: &<b>mut</b> Coin&lt;T&gt;,
    <a href="../../dependencies/kanari-system/coin.md#0x2_coin">coin</a>: Coin&lt;T&gt;,
    _ctx: &<b>mut</b> TxContext
) {
    <a href="../../dependencies/kanari-system/coin.md#0x2_coin_join">coin::join</a>(self, <a href="../../dependencies/kanari-system/coin.md#0x2_coin">coin</a>)
}
</code></pre>



</details>

<a name="0x2_pay_join_vec"></a>

## Function `join_vec`

Join everything in <code>coins</code> with <code>self</code>


<pre><code><b>public</b> entry <b>fun</b> <a href="../../dependencies/kanari-system/pay.md#0x2_pay_join_vec">join_vec</a>&lt;T&gt;(self: &<b>mut</b> <a href="../../dependencies/kanari-system/coin.md#0x2_coin_Coin">coin::Coin</a>&lt;T&gt;, coins: <a href="../../dependencies/move-stdlib/vector.md#0x1_vector">vector</a>&lt;<a href="../../dependencies/kanari-system/coin.md#0x2_coin_Coin">coin::Coin</a>&lt;T&gt;&gt;, _ctx: &<b>mut</b> <a href="../../dependencies/kanari-system/tx_context.md#0x2_tx_context_TxContext">tx_context::TxContext</a>)
</code></pre>



<details>
<summary>Implementation</summary>


<pre><code><b>public</b> entry <b>fun</b> <a href="../../dependencies/kanari-system/pay.md#0x2_pay_join_vec">join_vec</a>&lt;T&gt;(
    self: &<b>mut</b> Coin&lt;T&gt;,
    coins: <a href="../../dependencies/move-stdlib/vector.md#0x1_vector">vector</a>&lt;Coin&lt;T&gt;&gt;,
    _ctx: &<b>mut</b> TxContext
) {
    <b>assert</b>!(<a href="../../dependencies/move-stdlib/vector.md#0x1_vector_length">vector::length</a>(&coins) &lt;= <a href="../../dependencies/kanari-system/coin.md#0x2_coin_max_split_parts">coin::max_split_parts</a>(), <a href="../../dependencies/kanari-system/pay.md#0x2_pay_ETOO_MANY_COINS">ETOO_MANY_COINS</a>);
    <b>let</b> (i, len) = (0, <a href="../../dependencies/move-stdlib/vector.md#0x1_vector_length">vector::length</a>(&coins));
    <b>while</b> (i &lt; len) {
        <b>let</b> <a href="../../dependencies/kanari-system/coin.md#0x2_coin">coin</a> = <a href="../../dependencies/move-stdlib/vector.md#0x1_vector_pop_back">vector::pop_back</a>(&<b>mut</b> coins);
        <a href="../../dependencies/kanari-system/coin.md#0x2_coin_join">coin::join</a>(self, <a href="../../dependencies/kanari-system/coin.md#0x2_coin">coin</a>);
        i = i + 1
    };
    // safe because we've drained the <a href="../../dependencies/move-stdlib/vector.md#0x1_vector">vector</a>
    <a href="../../dependencies/move-stdlib/vector.md#0x1_vector_destroy_empty">vector::destroy_empty</a>(coins)
}
</code></pre>



</details>

<a name="0x2_pay_join_vec_and_transfer"></a>

## Function `join_vec_and_transfer`

Join a vector of <code>Coin</code> into a single object and transfer it to <code>receiver</code>.


<pre><code><b>public</b> entry <b>fun</b> <a href="../../dependencies/kanari-system/pay.md#0x2_pay_join_vec_and_transfer">join_vec_and_transfer</a>&lt;T&gt;(coins: <a href="../../dependencies/move-stdlib/vector.md#0x1_vector">vector</a>&lt;<a href="../../dependencies/kanari-system/coin.md#0x2_coin_Coin">coin::Coin</a>&lt;T&gt;&gt;, receiver: <b>address</b>, ctx: &<b>mut</b> <a href="../../dependencies/kanari-system/tx_context.md#0x2_tx_context_TxContext">tx_context::TxContext</a>)
</code></pre>



<details>
<summary>Implementation</summary>


<pre><code><b>public</b> entry <b>fun</b> <a href="../../dependencies/kanari-system/pay.md#0x2_pay_join_vec_and_transfer">join_vec_and_transfer</a>&lt;T&gt;(
    coins: <a href="../../dependencies/move-stdlib/vector.md#0x1_vector">vector</a>&lt;Coin&lt;T&gt;&gt;,
    receiver: <b>address</b>,
    ctx: &<b>mut</b> TxContext
) {
    <b>assert</b>!(receiver != <a href="../../dependencies/kanari-system/tx_context.md#0x2_tx_context_sender">tx_context::sender</a>(ctx), <a href="../../dependencies/kanari-system/pay.md#0x2_pay_ESELF_PAY">ESELF_PAY</a>);
    <b>assert</b>!(<a href="../../dependencies/move-stdlib/vector.md#0x1_vector_length">vector::length</a>(&coins) &gt; 0, <a href="../../dependencies/kanari-system/pay.md#0x2_pay_ENoCoins">ENoCoins</a>);
    <b>assert</b>!(
        <a href="../../dependencies/move-stdlib/vector.md#0x1_vector_length">vector::length</a>(&coins) &lt;= <a href="../../dependencies/kanari-system/coin.md#0x2_coin_max_split_parts">coin::max_split_parts</a>() + 1,
        <a href="../../dependencies/kanari-system/pay.md#0x2_pay_ETOO_MANY_COINS">ETOO_MANY_COINS</a>
    );

    <b>let</b> self = <a href="../../dependencies/move-stdlib/vector.md#0x1_vector_pop_back">vector::pop_back</a>(&<b>mut</b> coins);
    <a href="../../dependencies/kanari-system/pay.md#0x2_pay_join_vec">join_vec</a>(&<b>mut</b> self, coins, ctx);
    <a href="../../dependencies/kanari-system/transfer.md#0x2_transfer_public_transfer">transfer::public_transfer</a>(self, receiver)
}
</code></pre>



</details>

<a name="0x2_pay_join_vec_and_pay"></a>

## Function `join_vec_and_pay`

Join every coin into one primary object, split exactly <code>amount</code> into a
payment coin, then transfer only that payment to <code>receiver</code>. The primary
is saved once after all joins so its remaining balance is authoritative.


<pre><code><b>public</b> entry <b>fun</b> <a href="../../dependencies/kanari-system/pay.md#0x2_pay_join_vec_and_pay">join_vec_and_pay</a>&lt;T&gt;(coins: <a href="../../dependencies/move-stdlib/vector.md#0x1_vector">vector</a>&lt;<a href="../../dependencies/kanari-system/coin.md#0x2_coin_Coin">coin::Coin</a>&lt;T&gt;&gt;, amount: u64, receiver: <b>address</b>, ctx: &<b>mut</b> <a href="../../dependencies/kanari-system/tx_context.md#0x2_tx_context_TxContext">tx_context::TxContext</a>)
</code></pre>



<details>
<summary>Implementation</summary>


<pre><code><b>public</b> entry <b>fun</b> <a href="../../dependencies/kanari-system/pay.md#0x2_pay_join_vec_and_pay">join_vec_and_pay</a>&lt;T&gt;(
    coins: <a href="../../dependencies/move-stdlib/vector.md#0x1_vector">vector</a>&lt;Coin&lt;T&gt;&gt;,
    amount: u64,
    receiver: <b>address</b>,
    ctx: &<b>mut</b> TxContext
) {
    <b>let</b> primary = <a href="../../dependencies/move-stdlib/vector.md#0x1_vector_pop_back">vector::pop_back</a>(&<b>mut</b> coins);
    <a href="../../dependencies/kanari-system/pay.md#0x2_pay_join_vec">join_vec</a>(&<b>mut</b> primary, coins, ctx);
    <b>let</b> payment = <a href="../../dependencies/kanari-system/coin.md#0x2_coin_split">coin::split</a>(&<b>mut</b> primary, amount, ctx);
    <a href="../../dependencies/kanari-system/object.md#0x2_object_save_object">object::save_object</a>(&primary);
    <a href="../../dependencies/kanari-system/pay.md#0x2_pay_keep">keep</a>(primary, ctx);
    <a href="../../dependencies/kanari-system/transfer.md#0x2_transfer_public_transfer">transfer::public_transfer</a>(payment, receiver)
}
</code></pre>



</details>

<a name="0x2_pay_join_vec_and_transfer_checked"></a>

## Function `join_vec_and_transfer_checked`

Regulated join: like <code>join_vec_and_transfer</code>, but aborts <code><a href="../../dependencies/kanari-system/pay.md#0x2_pay_EDENIED">EDENIED</a></code> when
either end of the transfer is on the shared deny list for the coin
type, or when the type is paused. <code>join_vec_and_transfer</code> deliberately
skips the check (permissionless coin path).


<pre><code><b>public</b> entry <b>fun</b> <a href="../../dependencies/kanari-system/pay.md#0x2_pay_join_vec_and_transfer_checked">join_vec_and_transfer_checked</a>&lt;T&gt;(coins: <a href="../../dependencies/move-stdlib/vector.md#0x1_vector">vector</a>&lt;<a href="../../dependencies/kanari-system/coin.md#0x2_coin_Coin">coin::Coin</a>&lt;T&gt;&gt;, receiver: <b>address</b>, deny: &<a href="../../dependencies/kanari-system/deny_list.md#0x2_deny_list_DenyList">deny_list::DenyList</a>, ctx: &<b>mut</b> <a href="../../dependencies/kanari-system/tx_context.md#0x2_tx_context_TxContext">tx_context::TxContext</a>)
</code></pre>



<details>
<summary>Implementation</summary>


<pre><code><b>public</b> entry <b>fun</b> <a href="../../dependencies/kanari-system/pay.md#0x2_pay_join_vec_and_transfer_checked">join_vec_and_transfer_checked</a>&lt;T&gt;(
    coins: <a href="../../dependencies/move-stdlib/vector.md#0x1_vector">vector</a>&lt;Coin&lt;T&gt;&gt;,
    receiver: <b>address</b>,
    deny: &DenyList,
    ctx: &<b>mut</b> TxContext
) {
    <b>assert</b>!(!<a href="../../dependencies/kanari-system/coin.md#0x2_coin_deny_list_contains">coin::deny_list_contains</a>&lt;T&gt;(deny, <a href="../../dependencies/kanari-system/tx_context.md#0x2_tx_context_sender">tx_context::sender</a>(ctx)), <a href="../../dependencies/kanari-system/pay.md#0x2_pay_EDENIED">EDENIED</a>);
    <b>assert</b>!(!<a href="../../dependencies/kanari-system/coin.md#0x2_coin_deny_list_contains">coin::deny_list_contains</a>&lt;T&gt;(deny, receiver), <a href="../../dependencies/kanari-system/pay.md#0x2_pay_EDENIED">EDENIED</a>);
    <b>assert</b>!(!<a href="../../dependencies/kanari-system/coin.md#0x2_coin_deny_list_paused">coin::deny_list_paused</a>&lt;T&gt;(deny), <a href="../../dependencies/kanari-system/pay.md#0x2_pay_EDENIED">EDENIED</a>);
    <a href="../../dependencies/kanari-system/pay.md#0x2_pay_join_vec_and_transfer">join_vec_and_transfer</a>(coins, receiver, ctx)
}
</code></pre>



</details>


[//]: # ("File containing references which can be used from documentation")

[Move Language]: https://github.com/move-language/move
[Kanari]: https://github.com/kanari-network/kanari-sdk
[Move Book]: https://move-language.github.io/move/
[Governance Module]: governance.md
