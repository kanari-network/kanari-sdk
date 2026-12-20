"use client";

import Link from "next/link";
import { Suspense, useEffect, useRef, useState } from "react";
import { useSearchParams } from "next/navigation";
import TransactionDetailsModal from "../components/TransactionDetailsModal";
import PaginationBar from "../components/PaginationBar";
import {
  asArray,
  CopyButton,
  describeTransactionLifecycle,
  EmptyState,
  PageHeader,
  RawDetails,
  readAddress,
  readString,
  SearchForm,
  StatusPill,
  stripHexPrefix,
} from "../components/ExplorerUI";
import {
  countAllTransactions,
  countTransactions,
  getAllTransactions,
  getTransaction,
} from "../lib/rpc";
import { useTxPager, type TxPager } from "../lib/useTxPager";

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

function summarizePublishedModules(functions: string[]) {
  const grouped = new Map<string, number>();
  for (const item of functions) {
    const parts = item.split("::");
    if (parts.length < 3) continue;
    const modulePath = parts.slice(0, -1).join("::");
    grouped.set(modulePath, (grouped.get(modulePath) ?? 0) + 1);
  }
  return Array.from(grouped.entries()).map(([modulePath, functionCount]) => ({
    modulePath,
    functionCount,
  }));
}

function TxContent() {
  const searchParams = useSearchParams();
  const initialQuery = (searchParams.get("hash") ?? "").trim();
  const [search, setSearch] = useState(searchParams.get("hash") ?? "");
  const [mode, setMode] = useState<"list" | "hash">(
    initialQuery.length > 40 ? "hash" : "list",
  );
  const [listOwner, setListOwner] = useState<string | undefined>(
    initialQuery.length > 40 || !initialQuery ? undefined : initialQuery,
  );
  const [hashRows, setHashRows] = useState<unknown[]>([]);
  const [hashLoading, setHashLoading] = useState(initialQuery.length > 40);
  const [reloadTick, setReloadTick] = useState(0);
  const [selectedTransaction, setSelectedTransaction] = useState<unknown>(null);
  const [modalOpen, setModalOpen] = useState(false);
  const [modalLoading, setModalLoading] = useState(false);
  const paramsEffectRef = useRef(false);

  const pager = useTxPager({
    owner: listOwner,
    enabled: mode === "list",
    fetchPage: (pageSize, cursor, owner) =>
      getAllTransactions(pageSize, owner, cursor).then((response) =>
        asArray(response),
      ),
    fetchCount: (owner) =>
      owner ? countTransactions(owner) : countAllTransactions(),
    refreshMs: 10000,
    resetToken: reloadTick,
  });

  async function loadHash(query: string) {
    setHashLoading(true);
    try {
      const transaction = await getTransaction(query);
      setHashRows(transaction ? [transaction] : []);
    } catch {
      setHashRows([]);
    } finally {
      setHashLoading(false);
    }
  }

  function submitSearch() {
    const query = search.trim();
    if (query.length > 40) {
      setMode("hash");
      void loadHash(query);
    } else {
      setMode("list");
      setListOwner(query || undefined);
      setReloadTick((tick) => tick + 1);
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
    const query = (searchParams.get("hash") ?? "").trim();
    if (!paramsEffectRef.current) {
      paramsEffectRef.current = true;
      if (query.length > 40) void loadHash(query);
      return;
    }
    if (query.length > 40) {
      setMode("hash");
      void loadHash(query);
    } else {
      setMode("list");
      setListOwner(query || undefined);
      setReloadTick((tick) => tick + 1);
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [searchParams]);

  const rows = mode === "hash" ? hashRows : pager.rows;
  const listLoading =
    mode === "hash" ? hashLoading : pager.loading || pager.navigating;

  return (
    <div className="explorer-wrap">
      <PageHeader
        eyebrow="Network Activity"
        title="Transaction"
        accent="Explorer."
        description="Search transaction hashes, inspect sender activity, and watch the latest Kanari operations refresh in near real time."
      >
        <SearchForm
          value={search}
          onChange={setSearch}
          onSubmit={submitSearch}
          placeholder="Filter by hash or address"
          buttonLabel="Filter"
        />
      </PageHeader>

      <PanelTransactions
        transactions={rows}
        loading={listLoading}
        pager={mode === "list" ? pager : null}
        onOpen={openTransaction}
      />
      <RawDetails label="Developer: latest transaction JSON" value={rows} />

      <TransactionDetailsModal
        open={modalOpen}
        loading={modalLoading}
        transaction={selectedTransaction}
        onClose={() => setModalOpen(false)}
      />
    </div>
  );
}

function PanelTransactions({
  transactions,
  loading,
  pager,
  onOpen,
}: {
  transactions: unknown[];
  loading: boolean;
  pager: TxPager | null;
  onOpen: (hash: string) => void;
}) {
  const total = pager?.total ?? null;
  const pageIndex = pager?.pageIndex ?? 0;
  const totalPages =
    pager?.totalPages ??
    (pager ? (pager.canNext ? pageIndex + 2 : pageIndex + 1) : 1);
  const rangeStart = pager ? pageIndex * pager.pageSize + 1 : 1;
  const rangeEnd = rangeStart + transactions.length - 1;
  const subtitle =
    total != null && transactions.length > 0
      ? `Showing ${rangeStart.toLocaleString()}-${rangeEnd.toLocaleString()} of ${total.toLocaleString()} transactions`
      : `Showing ${transactions.length} operations`;
  return (
    <section className="panel">
      <div className="panel-head">
        <div>
          <h2 className="panel-title">Latest Transactions</h2>
          <p className="panel-subtitle">{subtitle}</p>
        </div>
        <StatusPill
          label={loading ? "Syncing" : "Live"}
          state={loading ? "warn" : "ok"}
        />
      </div>
      {loading && transactions.length === 0 ? (
        <EmptyState loading label="Fetching network activity..." />
      ) : null}
      {!loading && transactions.length === 0 ? (
        <EmptyState label="No transactions found." />
      ) : null}
      {transactions.length > 0 ? (
        <div className="data-list">
          {transactions.map((transaction, index) => {
            const fallbackHash = `transaction-${index}`;
            const hash = readTransactionHash(transaction, fallbackHash);
            const canOpen = hash !== fallbackHash;
            const lifecycle = describeTransactionLifecycle(transaction);
            const senderAddress = readAddress(
              transaction,
              "sender_address",
              "sender",
            );
            const txType = readString(transaction, "tx_type", "operation");
            const publishedModule = readString(transaction, "module", "-");
            const publishedFunctionCount = readArrayLength(
              transaction,
              "module_functions",
            );
            const publishedModules = summarizePublishedModules(
              Array.isArray(
                (transaction as Record<string, unknown>)?.module_functions,
              )
                ? ((transaction as Record<string, unknown>)
                    .module_functions as string[])
                : [],
            );
            const objectInputs = readArrayLength(transaction, "object_inputs");
            const objectChanges = readEffectArrayLength(
              transaction,
              "object_changes",
            );
            const graphEdges = readEffectArrayLength(
              transaction,
              "causal_edges",
            );
            const isPublishTx =
              txType === "publish_module" || txType === "publish_package";
            return (
              <div className="data-row" key={`${hash}-${index}`}>
                <div>
                  <p className="tiny-label">Txn Hash</p>
                  <span className="copy-row copy-row--wrap">
                    {canOpen ? (
                      <button
                        className="hash-button mono break-anywhere"
                        type="button"
                        onClick={() => onOpen(hash)}
                      >
                        {hash}
                      </button>
                    ) : (
                      <span className="mono muted-text">{hash}</span>
                    )}
                    {canOpen ? (
                      <CopyButton value={hash} label="Copy transaction hash" />
                    ) : null}
                  </span>
                </div>
                <div>
                  <p className="tiny-label">Type</p>
                  <span className="tag">{txType.replace(/_/g, " ")}</span>
                </div>
                <div>
                  <p className="tiny-label">Sender</p>
                  {senderAddress === "-" ? (
                    <span className="mono muted-text">-</span>
                  ) : (
                    <span className="copy-row copy-row--wrap">
                      <Link
                        className="text-link mono break-anywhere"
                        href={`/account?address=${encodeURIComponent(senderAddress)}`}
                      >
                        {senderAddress}
                      </Link>
                      <CopyButton
                        value={senderAddress}
                        label="Copy sender address"
                      />
                    </span>
                  )}
                </div>
                <div>
                  <p className="tiny-label">Status</p>
                  <StatusPill label={lifecycle.label} state={lifecycle.state} />
                  {lifecycle.detail ? (
                    <div className="mono muted-text">{lifecycle.detail}</div>
                  ) : null}
                </div>
                <div>
                  <p className="tiny-label">
                    {isPublishTx ? "Published" : "Objects"}
                  </p>
                  {isPublishTx ? (
                    <div className="tx-publish-summary">
                      <strong className="mono break-anywhere">
                        {publishedModules.length > 1
                          ? `${publishedModules.length} modules / ${publishedFunctionCount} functions`
                          : `${publishedModule}${publishedFunctionCount > 0 ? ` (${publishedFunctionCount} functions)` : ""}`}
                      </strong>
                      {publishedModules.length > 0 ? (
                        <span className="muted-text mono break-anywhere">
                          {publishedModules
                            .slice(0, 2)
                            .map((module) => module.modulePath)
                            .join(" | ")}
                          {publishedModules.length > 2
                            ? ` | +${publishedModules.length - 2} more`
                            : ""}
                        </span>
                      ) : null}
                    </div>
                  ) : (
                    <span className="mono muted-text">
                      {`${objectInputs} inputs / ${objectChanges} changes / ${graphEdges} edges`}
                    </span>
                  )}
                </div>
              </div>
            );
          })}
        </div>
      ) : null}
      {pager && transactions.length > 0 ? (
        <PaginationBar
          pageIndex={pageIndex}
          totalPages={totalPages}
          pageSize={pager.pageSize}
          disabled={pager.navigating}
          onPage={(index) => pager.goToPage(index)}
          onPageSize={(size) => pager.changePageSize(size)}
        />
      ) : null}
    </section>
  );
}

export default function TxPage() {
  return (
    <Suspense fallback={<EmptyState loading label="Loading explorer..." />}>
      <TxContent />
    </Suspense>
  );
}
