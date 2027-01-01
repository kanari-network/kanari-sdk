"use client";

import { Suspense, useEffect, useState } from "react";
import Link from "next/link";
import { useSearchParams } from "next/navigation";
import TransactionDetailsModal from "../components/TransactionDetailsModal";
import { NftArtwork } from "../components/NftArtwork";
import PaginationBar from "../components/PaginationBar";
import {
  asArray,
  CopyButton,
  describeTransactionLifecycle,
  EmptyState,
  formatBalance,
  formatGasFee,
  normalizeAddress,
  PageHeader,
  RawDetails,
  readString,
  SearchForm,
  shortHash,
  StatusPill,
  stripHexPrefix,
} from "../components/ExplorerUI";
import {
  countTransactions,
  getAccount,
  getAllBalances,
  getAllTransactions,
  getOwnedNfts,
  getOwnedKrc1155Balances,
  getOwnedObjects,
  getTokens,
  getTransaction,
  getAccountPackages,
  getObjects,
} from "../lib/rpc";
import { useTxPager, type TxPager } from "../lib/useTxPager";

type AccountTab =
  | "coins"
  | "nfts"
  | "krc1155"
  | "objects"
  | "packages"
  | "activity";

/**
 * No fallback: returns decimals string only when API/registry has it,
 * otherwise null so formatBalance shows explicit unknown.
 */
function readDecimals(...candidates: unknown[]) {
  for (const candidate of candidates) {
    if (candidate === null || candidate === undefined || candidate === "")
      continue;
    const text = String(candidate).trim();
    if (text) return text;
  }
  return null;
}

function readBytes(value: unknown, key: string) {
  const record =
    typeof value === "object" && value !== null && !Array.isArray(value)
      ? (value as Record<string, unknown>)
      : {};
  const item = record[key];
  if (!Array.isArray(item)) return [];
  return item.filter(
    (entry): entry is number =>
      typeof entry === "number" && Number.isFinite(entry),
  );
}

function readArrayField(value: unknown, key: string) {
  const record =
    typeof value === "object" && value !== null && !Array.isArray(value)
      ? (value as Record<string, unknown>)
      : {};
  const item = record[key];
  return Array.isArray(item) ? item : [];
}

function formatHex(bytes: number[]) {
  if (bytes.length === 0) return "-";
  return `0x${bytes.map((byte) => Math.max(0, Math.min(255, byte)).toString(16).padStart(2, "0")).join("")}`;
}

function readCoinBalanceMist(bytes: number[]) {
  if (bytes.length < 40) return null;
  let value = BigInt(0);
  for (let index = 0; index < 8; index += 1) {
    value +=
      BigInt(Math.max(0, Math.min(255, bytes[32 + index]))) <<
      BigInt(index * 8);
  }
  return value.toString();
}

function isCoinType(type: string) {
  return type.includes("::coin::Coin<");
}

function tokenIconUrl(token: unknown, symbol: string) {
  const icon = readString(
    token,
    "icon_url",
    readString(token, "logo_url", readString(token, "image_url", "")),
  );
  return icon || (symbol.toUpperCase() === "KANARI" ? "/kariicon1.png" : "");
}

function TokenLogo({ token, symbol }: { token: unknown; symbol: string }) {
  const [failed, setFailed] = useState(false);
  const icon = tokenIconUrl(token, symbol);

  return (
    <span className="token-logo" aria-hidden="true">
      {icon && !failed ? (
        <img src={icon} alt="" onError={() => setFailed(true)} />
      ) : (
        symbol.slice(0, 2).toUpperCase()
      )}
    </span>
  );
}

function normalizeTokenType(value: string) {
  return value.trim().toLowerCase();
}

function dedupeObjects(values: unknown[]) {
  const seen = new Set<string>();
  return values.filter((value, index) => {
    const id = readString(
      value,
      "object_id",
      readString(value, "id", `object-${index}`),
    );
    const normalized = id.toLowerCase();
    if (seen.has(normalized)) return false;
    seen.add(normalized);
    return true;
  });
}

function readTransactionHash(transaction: unknown, fallback: string) {
  return stripHexPrefix(
    readString(
      transaction,
      "hash",
      readString(
        transaction,
        "tx_hash",
        readString(
          transaction,
          "transaction_hash",
          readString(transaction, "digest", fallback),
        ),
      ),
    ),
  );
}

function readObject(source: unknown, key: string) {
  if (typeof source !== "object" || source === null || Array.isArray(source))
    return null;
  const value = (source as Record<string, unknown>)[key];
  if (typeof value !== "object" || value === null || Array.isArray(value))
    return null;
  return value as Record<string, unknown>;
}

function readArrayLength(source: unknown, key: string) {
  if (typeof source !== "object" || source === null || Array.isArray(source))
    return 0;
  const value = (source as Record<string, unknown>)[key];
  return Array.isArray(value) ? value.length : 0;
}

function readEffectArrayLength(transaction: unknown, key: string) {
  const effects = readObject(transaction, "effects");
  if (!effects) return 0;
  const value = effects[key];
  return Array.isArray(value) ? value.length : 0;
}

function readOwnerKindLabel(value: unknown) {
  if (typeof value !== "object" || value === null || Array.isArray(value))
    return "address owner";
  const ownerKind = (value as Record<string, unknown>).owner_kind;
  if (typeof ownerKind === "string" && ownerKind)
    return ownerKind.replace(/_/g, " ");
  if (ownerKind && typeof ownerKind === "object" && !Array.isArray(ownerKind)) {
    const record = ownerKind as Record<string, unknown>;
    if ("AddressOwner" in record) return "address owner";
    if ("Shared" in record) return "shared";
    if ("Immutable" in record) return "immutable";
    if ("ObjectOwner" in record) return "object owner";
  }
  return "address owner";
}

function AccountContent() {
  const searchParams = useSearchParams();
  const [address, setAddress] = useState(() =>
    normalizeAddress(searchParams.get("address") ?? ""),
  );
  const [account, setAccount] = useState<unknown>(null);
  const [balances, setBalances] = useState<unknown[]>([]);
  const [tokenRegistry, setTokenRegistry] = useState<unknown[]>([]);
  const [nfts, setNfts] = useState<unknown[]>([]);
  const [krc1155Balances, setKrc1155Balances] = useState<unknown[]>([]);
  const [objects, setObjects] = useState<unknown[]>([]);
  const [activeTab, setActiveTab] = useState<AccountTab>("coins");
  const [loading, setLoading] = useState(false);
  const [selectedTransaction, setSelectedTransaction] = useState<unknown>(null);
  const [modalOpen, setModalOpen] = useState(false);
  const [modalLoading, setModalLoading] = useState(false);
  const [activityOwner, setActivityOwner] = useState<string | null>(null);
  const [activityTick, setActivityTick] = useState(0);
  const [publishedModules, setPublishedModules] = useState<unknown[]>([]);

  const activityPager = useTxPager({
    owner: activityOwner ?? undefined,
    enabled: activityOwner !== null,
    fetchPage: (pageSize, cursor, owner) =>
      getAllTransactions(pageSize, owner, cursor).then((response) =>
        asArray(response),
      ),
    fetchCount: (owner) => countTransactions(owner),
    resetToken: activityTick,
  });

  async function loadAccount(target = address) {
    const trimmed = target.trim();
    if (!trimmed) return;

    // Activity list is paged by the cursor pager; start its (re)load now so
    // it fetches in parallel with the rest of the account state.
    setActivityOwner(trimmed);
    setActivityTick((tick) => tick + 1);
    setLoading(true);
    try {
      const [
        accountData,
        balanceData,
        nftData,
        krc1155Data,
        objectData,
        ownerFieldData,
        registryData,
      ] = await Promise.all([
        getAccount(trimmed).catch(() => null),
        getAllBalances(trimmed).catch(() => []),
        getOwnedNfts(trimmed).catch(() => []),
        getOwnedKrc1155Balances(trimmed).catch(() => []),
        getOwnedObjects(trimmed).catch(() => []),
        // Owner-field matches regardless of kind: shared system objects
        // (owner 0x0) and immutable packages are invisible to the owned
        // index, so merge them in (deduped) for this address view.
        getObjects({ owner: trimmed }).catch(() => []),
        getTokens().catch(() => []),
      ]);
      setAccount(accountData);
      setBalances(asArray(balanceData));
      setTokenRegistry(asArray(registryData));
      setNfts(asArray(nftData));
      setKrc1155Balances(asArray(krc1155Data));
      setObjects(
        dedupeObjects([
          ...asArray(objectData),
          ...asArray(ownerFieldData),
          ...readArrayField(accountData, "owned_objects"),
        ]),
      );
      const pkgData = await getAccountPackages(trimmed).catch(() => []);
      setPublishedModules(asArray(pkgData));
    } finally {
      setLoading(false);
    }
  }

  async function openTransaction(hash: string) {
    setModalOpen(true);
    setModalLoading(true);
    setSelectedTransaction(null);
    try {
      setSelectedTransaction(await getTransaction(hash));
    } catch {
      setSelectedTransaction(null);
    } finally {
      setModalLoading(false);
    }
  }

  useEffect(() => {
    const queryAddress = searchParams.get("address");
    if (queryAddress) {
      const timeout = window.setTimeout(() => {
        void loadAccount(queryAddress);
      }, 0);
      return () => window.clearTimeout(timeout);
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [searchParams]);

  const activityRows = activityPager.rows;
  const activityTotalPages =
    activityPager.totalPages ??
    (activityPager.canNext
      ? activityPager.pageIndex + 2
      : activityPager.pageIndex + 1);
  const activityRangeStart =
    activityPager.pageIndex * activityPager.pageSize + 1;
  const activityRangeEnd = activityRangeStart + activityRows.length - 1;
  const activitySubtitle =
    activityPager.total != null && activityRows.length > 0
      ? `Showing ${activityRangeStart.toLocaleString()}-${activityRangeEnd.toLocaleString()} of ${activityPager.total.toLocaleString()} transactions`
      : `Showing ${activityRows.length} transactions`;
  const packages = (() => {
    const byId = new Map<
      string,
      { packageId: string; modules: Record<string, unknown>[] }
    >();
    for (const item of publishedModules) {
      const r = (item ?? {}) as Record<string, unknown>;
      const packageId = normalizeAddress(
        readString(r, "address", ""),
      ).toLowerCase();
      if (!packageId) continue;
      const e = byId.get(packageId) ?? { packageId, modules: [] };
      e.modules.push(r);
      byId.set(packageId, e);
    }
    return Array.from(byId.values())
      .map((p) => ({
        ...p,
        modules: p.modules.sort((a, b) =>
          readString(a, "name").localeCompare(readString(b, "name")),
        ),
      }))
      .sort((a, b) => a.packageId.localeCompare(b.packageId));
  })();

  return (
    <div className="explorer-wrap">
      <PageHeader
        eyebrow="Account Lookup"
        title="Account"
        accent="Explorer."
        description="Inspect balances, NFTs, and transaction activity for any Kanari account address."
      >
        <SearchForm
          value={address}
          onChange={setAddress}
          onSubmit={() => loadAccount()}
          placeholder="Enter address 0x..."
        />
      </PageHeader>

      {account ? (
        <section className="panel account-state-panel">
          <div className="panel-head">
            <div>
              <h2 className="panel-title">Account State</h2>
              <div className="panel-subtitle mono account-address-copy">
                <span className="copy-row copy-row--wrap">
                  <span className="break-anywhere">
                    {normalizeAddress(readString(account, "address", address))}
                  </span>
                  <CopyButton
                    value={normalizeAddress(
                      readString(account, "address", address),
                    )}
                    label="Copy account address"
                  />
                </span>
              </div>
            </div>
            <StatusPill
              label={`Objects ${readString(account, "owned_object_count", String(objects.length))}`}
            />
          </div>
        </section>
      ) : null}

      <div className="tabs">
        {[
          ["coins", `Coins ${balances.length}`],
          ["nfts", `NFTs ${nfts.length}`],
          ["krc1155", `KRC-1155 ${krc1155Balances.length}`],
          ["objects", `Objects ${objects.length}`],
          ["packages", `Packages ${packages.length}`],
          [
            "activity",
            `Activity ${activityPager.total ?? activityRows.length}`,
          ],
        ].map(([id, label]) => (
          <button
            className={`tab ${activeTab === id ? "tab--active" : ""}`}
            key={id}
            type="button"
            onClick={() => setActiveTab(id as AccountTab)}
          >
            {label}
          </button>
        ))}
      </div>

      {loading ? <EmptyState loading label="Loading account data..." /> : null}

      {!loading && activeTab === "coins" ? (
        <section className="panel">
          <div className="panel-head">
            <h2 className="panel-title">Coin Balances</h2>
          </div>
          {balances.length === 0 ? (
            <EmptyState label="No balances found." />
          ) : null}
          <div className="data-list">
            {balances.map((token, index) => {
              const tokenType = readString(
                token,
                "token_type",
                readString(token, "token", readString(token, "symbol", "-")),
              );
              const symbol = readString(
                token,
                "symbol",
                tokenType.split("::").slice(-1)[0] || "Token",
              );
              const metadata = tokenRegistry.find(
                (entry) =>
                  normalizeTokenType(
                    readString(
                      entry,
                      "token_type",
                      readString(entry, "token", ""),
                    ),
                  ) === normalizeTokenType(tokenType),
              );
              // No fallback: API decimals (เช่น THB = 6) → registry, ไม่มีคือ null
              const tokenRecord = (token ?? {}) as Record<string, unknown>;
              const metadataRecord = (metadata ?? {}) as Record<
                string,
                unknown
              >;
              const tokenDecimals = readDecimals(
                tokenRecord["decimals"],
                metadataRecord["decimals"],
              );
              return (
                <div
                  className="data-row data-row--account"
                  key={`${tokenType}-${index}`}
                >
                  <div className="token-identity primary-text">
                    <TokenLogo token={metadata ?? token} symbol={symbol} />
                    <span>
                      <strong>
                        <Link
                          className="text-link"
                          href={`/coins/${encodeURIComponent(tokenType)}`}
                        >
                          {readString(
                            token,
                            "name",
                            readString(metadata, "name", symbol),
                          )}
                        </Link>
                      </strong>
                      <span className="muted-text mono">{tokenType}</span>
                    </span>
                  </div>
                  <div>
                    <p className="tiny-label">Balance</p>
                    <span className="mono">
                      {formatBalance(
                        readString(
                          token,
                          "amount",
                          readString(token, "balance", "0"),
                        ),
                        tokenDecimals,
                      )}{" "}
                      {symbol}
                    </span>
                  </div>
                </div>
              );
            })}
          </div>
        </section>
      ) : null}

      {!loading && activeTab === "nfts" ? (
        nfts.length === 0 ? (
          <EmptyState label="No NFTs owned by this address." />
        ) : (
          <div className="nft-grid">
            {nfts.map((nft, index) => {
              const objectId = readString(nft, "object_id", `nft-${index}`);
              return (
                <Link
                  className="nft-card"
                  href={`/nft/item/${encodeURIComponent(objectId)}`}
                  key={objectId}
                >
                  <NftArtwork
                    item={nft}
                    fallback={`#${objectId.slice(-4)}`}
                    alt={readString(nft, "name", "Owned NFT artwork")}
                  />
                  <div className="nft-copy">
                    <strong className="primary-text mono">
                      {shortHash(objectId)}
                    </strong>
                    <p className="muted-text">
                      {readString(nft, "type", "NFT")}
                    </p>
                  </div>
                </Link>
              );
            })}
          </div>
        )
      ) : null}

      {!loading && activeTab === "krc1155" ? (
        krc1155Balances.length === 0 ? (
          <EmptyState label="No KRC-1155 balances owned by this address." />
        ) : (
          <div className="data-list">
            {krc1155Balances.map((balance, index) => {
              const objectId = readString(
                balance,
                "object_id",
                `krc1155-${index}`,
              );
              return (
                <div className="data-row data-row--account" key={objectId}>
                  <div className="token-identity primary-text">
                    <span className="token-logo" aria-hidden="true">
                      1155
                    </span>
                    <span>
                      <strong className="mono">
                        {readString(balance, "name", shortHash(objectId))}
                      </strong>
                      <span className="muted-text mono">
                        {readString(balance, "token_type", "-")}
                      </span>
                    </span>
                  </div>
                  <div>
                    <p className="tiny-label">Amount</p>
                    <span className="mono">
                      {readString(balance, "amount", "0")}
                    </span>
                  </div>
                  <div>
                    <p className="tiny-label">Max supply</p>
                    <span className="mono">
                      {readString(balance, "max_supply", "-")}
                    </span>
                  </div>
                </div>
              );
            })}
          </div>
        )
      ) : null}

      {!loading && activeTab === "activity" ? (
        <section className="panel">
          <div className="panel-head">
            <div>
              <h2 className="panel-title">Account Activity</h2>
              <p className="panel-subtitle">{activitySubtitle}</p>
            </div>
            <StatusPill
              label={
                activityPager.loading || activityPager.navigating
                  ? "Syncing"
                  : "Live"
              }
              state={
                activityPager.loading || activityPager.navigating
                  ? "warn"
                  : "ok"
              }
            />
          </div>
          {activityRows.length === 0 ? (
            activityPager.loading ? (
              <EmptyState loading label="Loading activity..." />
            ) : (
              <EmptyState label="No transactions found." />
            )
          ) : null}
          <div className="data-list">
            {activityRows.map((transaction, index) => {
              const fallbackHash = `transaction-${index}`;
              const hash = readTransactionHash(transaction, fallbackHash);
              const canOpen = hash !== fallbackHash;
              const lifecycle = describeTransactionLifecycle(transaction);
              const objectInputs = readArrayLength(
                transaction,
                "object_inputs",
              );
              const objectChanges = readEffectArrayLength(
                transaction,
                "object_changes",
              );
              const graphEdges = readEffectArrayLength(
                transaction,
                "causal_edges",
              );
              const allTransfers = (() => {
                const t = (transaction as Record<string, unknown>)["transfers"];
                if (!Array.isArray(t)) return [];
                return t.filter(
                  (entry): entry is Record<string, unknown> =>
                    typeof entry === "object" && entry !== null,
                );
              })();
              const firstTransfer =
                allTransfers.length > 0 ? allTransfers[0] : null;
              const firstRecipient =
                firstTransfer?.["recipient"] != null
                  ? String(firstTransfer["recipient"])
                  : "";
              const gasFee = readString(transaction, "gas_fee", "");
              const transferEntries = allTransfers
                .map((entry) => {
                  const token =
                    entry["transfer_token_type"] != null
                      ? String(entry["transfer_token_type"])
                      : "";
                  const amount =
                    entry["transfer_amount"] != null
                      ? String(entry["transfer_amount"])
                      : "";
                  if (!amount) return null;
                  return {
                    // No fallback: transfer_decimals จาก API เท่านั้น (เช่น THB = 6)
                    text: `${formatBalance(amount, readDecimals(entry["transfer_decimals"]))} ${token.split("::").pop() || ""}`.trim(),
                  };
                })
                .filter((entry): entry is { text: string } => entry !== null);
              return (
                <div className="data-row" key={`${hash}-${index}`}>
                  <div>
                    <p className="tiny-label">Txn Hash</p>
                    <span className="copy-row copy-row--wrap">
                      {canOpen ? (
                        <button
                          className="hash-button mono break-anywhere"
                          type="button"
                          onClick={() => openTransaction(hash)}
                        >
                          {hash}
                        </button>
                      ) : (
                        <span className="mono muted-text">{hash}</span>
                      )}
                      {canOpen ? (
                        <CopyButton
                          value={hash}
                          label="Copy transaction hash"
                        />
                      ) : null}
                    </span>
                  </div>
                  <div>
                    <p className="tiny-label">Type</p>
                    <span className="tag">
                      {readString(transaction, "tx_type", "operation")}
                    </span>
                  </div>
                  <div>
                    <p className="tiny-label">Target</p>
                    {firstRecipient ? (
                      <span className="copy-row copy-row--wrap">
                        <Link
                          className="text-link mono break-anywhere"
                          href={`/account?address=${encodeURIComponent(firstRecipient)}`}
                        >
                          {shortHash(firstRecipient, 14, 10)}
                        </Link>
                        <CopyButton
                          value={firstRecipient}
                          label="Copy recipient address"
                        />
                      </span>
                    ) : (
                      <span className="mono muted-text">
                        {shortHash(readString(transaction, "module", "-"))}
                      </span>
                    )}
                  </div>
                  {transferEntries.length > 0 ? (
                    <div>
                      <p className="tiny-label">
                        Transfer
                        {transferEntries.length > 1
                          ? `s (${transferEntries.length})`
                          : ""}
                      </p>
                      {transferEntries.map((entry, entryIndex) => (
                        <div key={entryIndex} className="mono muted-text">
                          {entry.text}
                        </div>
                      ))}
                    </div>
                  ) : null}
                  {gasFee ? (
                    <div>
                      <p className="tiny-label">Gas Fee</p>
                      <span className="mono muted-text">
                        {formatGasFee(transaction, gasFee)}
                      </span>
                    </div>
                  ) : null}
                  <div>
                    <p className="tiny-label">Status</p>
                    <StatusPill
                      label={lifecycle.label}
                      state={lifecycle.state}
                    />
                    {lifecycle.detail ? (
                      <div className="mono muted-text">{lifecycle.detail}</div>
                    ) : null}
                  </div>
                  <div>
                    <p className="tiny-label">Objects</p>
                    <span className="mono muted-text">
                      {objectInputs} inputs / {objectChanges} changes /{" "}
                      {graphEdges} edges
                    </span>
                  </div>
                </div>
              );
            })}
          </div>
          {activityRows.length > 0 ? (
            <PaginationBar
              pageIndex={activityPager.pageIndex}
              totalPages={activityTotalPages}
              pageSize={activityPager.pageSize}
              disabled={activityPager.navigating}
              onPage={(index) => activityPager.goToPage(index)}
              onPageSize={(size) => activityPager.changePageSize(size)}
            />
          ) : null}
        </section>
      ) : null}

      {!loading && activeTab === "packages" ? (
        <section className="panel">
          <div className="panel-head">
            <div>
              <h2 className="panel-title">Packages</h2>
              <p className="panel-subtitle">
                Published modules for this account.
              </p>
            </div>
          </div>

          {packages.length === 0 ? (
            <EmptyState label="No packages found for this account." />
          ) : null}

          <div className="data-list">
            {packages.flatMap((pkg) =>
              pkg.modules.map((m, i) => {
                const name = readString(m, "name", `module-${i}`);
                const fullName = `${pkg.packageId}::${name}`;
                const fns = Array.isArray(m["functions"])
                  ? (m["functions"] as unknown[]).map(String)
                  : [];
                const deps = Array.isArray(m["dependencies"])
                  ? (m["dependencies"] as unknown[]).map(String)
                  : [];
                return (
                  <div
                    className="data-row data-row--module"
                    key={`${pkg.packageId}-${name}-${i}`}
                  >
                    <div className="object-main primary-text">
                      <p className="tiny-label">Module</p>
                      <span className="copy-row copy-row--inline">
                        <strong className="mono break-anywhere">
                          {fullName}
                        </strong>
                        <CopyButton value={fullName} label="Copy module" />
                      </span>
                    </div>

                    <div className="object-detail-grid">
                      <div className="object-detail-field">
                        <p className="tiny-label">Size</p>
                        <span className="mono">
                          {readString(m, "size", "-")}
                        </span>
                      </div>
                      <div className="object-detail-field">
                        <p className="tiny-label">Functions</p>
                        <span className="mono">
                          {readString(m, "function_count", String(fns.length))}
                        </span>
                      </div>
                      <div className="object-detail-field object-detail-field--wide">
                        <p className="tiny-label">Bytecode Hash</p>
                        <span className="mono break-anywhere">
                          {readString(m, "bytecode_hash", "-")}
                        </span>
                      </div>
                    </div>

                    {deps.length ? (
                      <details className="object-json-details module-functions-details">
                        <summary>Dependencies ({deps.length})</summary>
                        <div className="module-functions-list">
                          {deps.map((dep, idx) => (
                            <div
                              className="module-functions-list__item"
                              key={`${dep}-${idx}`}
                            >
                              <span className="mono break-anywhere">{dep}</span>
                            </div>
                          ))}
                        </div>
                      </details>
                    ) : null}

                    {fns.length ? (
                      <details className="object-json-details module-functions-details">
                        <summary>Functions ({fns.length})</summary>
                        <div className="module-functions-list">
                          {fns.map((fn, idx) => (
                            <div
                              className="module-functions-list__item"
                              key={`${fn}-${idx}`}
                            >
                              <span className="mono break-anywhere">{fn}</span>
                            </div>
                          ))}
                        </div>
                      </details>
                    ) : null}
                  </div>
                );
              }),
            )}
          </div>
        </section>
      ) : null}

      {!loading && activeTab === "objects" ? (
        <section className="panel">
          <div className="panel-head">
            <h2 className="panel-title">Owned Objects</h2>
          </div>
          {objects.length === 0 ? (
            <EmptyState label="No objects owned by this address." />
          ) : null}
          <div className="data-list">
            {objects.map((object, index) => {
              const objectId = readString(
                object,
                "object_id",
                readString(object, "id", `object-${index}`),
              );
              const objectType = readString(
                object,
                "type_name",
                readString(
                  object,
                  "type",
                  readString(object, "object_type", "-"),
                ),
              );
              const owner = readString(object, "owner", address);
              const ownerKind = readOwnerKindLabel(object);
              const dataBytes = readBytes(object, "data");
              const coinBalanceMist = isCoinType(objectType)
                ? readCoinBalanceMist(dataBytes)
                : null;
              // No fallback: decimals จาก balances/registry เท่านั้น ไม่มีคือ null
              const coinTokenType = (() => {
                const start = objectType.indexOf("<");
                const end = objectType.lastIndexOf(">");
                if (start < 0 || end <= start + 1) return "";
                return objectType.slice(start + 1, end).trim();
              })();
              const coinSource = coinTokenType
                ? ((balances.find(
                    (entry) =>
                      normalizeTokenType(
                        readString(
                          entry,
                          "token_type",
                          readString(entry, "token", ""),
                        ),
                      ) === normalizeTokenType(coinTokenType),
                  ) ??
                    tokenRegistry.find(
                      (entry) =>
                        normalizeTokenType(
                          readString(
                            entry,
                            "token_type",
                            readString(entry, "token", ""),
                          ),
                        ) === normalizeTokenType(coinTokenType),
                    ) ??
                    {}) as Record<string, unknown>)
                : null;
              const coinDecimals = coinSource
                ? readDecimals(coinSource["decimals"])
                : null;
              const objectJson =
                object && typeof object === "object" && !Array.isArray(object)
                  ? {
                      ...(object as Record<string, unknown>),
                      data_hex: formatHex(dataBytes),
                    }
                  : { value: object, data_hex: formatHex(dataBytes) };
              return (
                <div
                  className="data-row data-row--objects"
                  key={`${objectId}-${index}`}
                >
                  <div className="object-main primary-text">
                    <p className="tiny-label">Object ID</p>
                    <span className="copy-row copy-row--inline">
                      <strong className="mono break-anywhere">
                        {objectId}
                      </strong>
                      <CopyButton value={objectId} label="Copy object id" />
                    </span>
                  </div>

                  <div className="object-detail-grid">
                    <div className="object-detail-field object-detail-field--wide">
                      <p className="tiny-label">Type</p>
                      <span className="mono muted-text break-anywhere">
                        {objectType}
                      </span>
                    </div>
                    <div className="object-detail-field object-detail-field--wide">
                      <p className="tiny-label">Owner</p>
                      <span className="copy-row copy-row--inline">
                        <span className="mono muted-text break-anywhere">
                          {normalizeAddress(owner)}
                        </span>
                        <CopyButton
                          value={normalizeAddress(owner)}
                          label="Copy owner address"
                        />
                      </span>
                    </div>
                    <div className="object-detail-field">
                      <p className="tiny-label">Owner Kind</p>
                      <span className="mono">{ownerKind}</span>
                    </div>
                    <div className="object-detail-field">
                      <p className="tiny-label">Version</p>
                      <span className="mono">
                        {readString(object, "version", "-")}
                      </span>
                    </div>
                    <div className="object-detail-field">
                      <p className="tiny-label">Digest</p>
                      <span className="mono break-anywhere">
                        {readString(object, "digest", "-")}
                      </span>
                    </div>
                    <div className="object-detail-field">
                      <p className="tiny-label">Data Bytes</p>
                      <span className="mono">
                        {dataBytes.length.toLocaleString()}
                      </span>
                    </div>
                    {coinBalanceMist !== null ? (
                      <div className="object-detail-field">
                        <p className="tiny-label">Coin Balance</p>
                        <span className="mono">
                          {formatBalance(coinBalanceMist, coinDecimals)}
                        </span>
                      </div>
                    ) : null}
                    <div className="object-detail-field">
                      <p className="tiny-label">Status</p>
                      <StatusPill
                        label={readString(object, "status", "owned")}
                      />
                    </div>
                  </div>

                  <details className="object-json-details">
                    <summary>Object JSON</summary>
                    <pre className="custom-scrollbar">
                      {JSON.stringify(objectJson, null, 2)}
                    </pre>
                  </details>
                </div>
              );
            })}
          </div>
        </section>
      ) : null}

      <RawDetails
        label="Developer: raw account state"
        value={{ account, balances, nfts, objects, transactions: activityRows }}
      />
      <TransactionDetailsModal
        open={modalOpen}
        loading={modalLoading}
        transaction={selectedTransaction}
        onClose={() => setModalOpen(false)}
      />
    </div>
  );
}

export default function AccountPage() {
  return (
    <Suspense
      fallback={<EmptyState loading label="Loading account explorer..." />}
    >
      <AccountContent />
    </Suspense>
  );
}
