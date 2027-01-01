import {
  describeTransactionLifecycle,
  EmptyState,
  formatBalance,
  formatGasFee,
  RawDetails,
  readAddress,
  readString,
  shortHash,
  StatusPill,
  stripHexPrefix,
} from "./ExplorerUI";
import ObjectGraphView from "./ObjectGraphView";

function readFirstString(value: unknown, keys: string[], fallback = "-") {
  for (const key of keys) {
    const item = readString(value, key, "");
    if (item) return item;
  }

  return fallback;
}

function readOptionalArray(value: unknown, key: string) {
  if (typeof value !== "object" || value === null || Array.isArray(value))
    return [];
  const item = (value as Record<string, unknown>)[key];
  return Array.isArray(item) ? item.map((entry) => String(entry)) : [];
}

function readArrayLength(value: unknown, key: string) {
  if (typeof value !== "object" || value === null || Array.isArray(value))
    return 0;
  const item = (value as Record<string, unknown>)[key];
  return Array.isArray(item) ? item.length : 0;
}

function readObject(value: unknown, key: string) {
  if (typeof value !== "object" || value === null || Array.isArray(value))
    return null;
  const item = (value as Record<string, unknown>)[key];
  return item && typeof item === "object" && !Array.isArray(item)
    ? (item as Record<string, unknown>)
    : null;
}

function readArray(value: unknown, key: string) {
  if (typeof value !== "object" || value === null || Array.isArray(value))
    return [];
  const item = (value as Record<string, unknown>)[key];
  return Array.isArray(item) ? item : [];
}

function readBooleanField(value: unknown, key: string) {
  if (typeof value !== "object" || value === null || Array.isArray(value))
    return "false";
  const item = (value as Record<string, unknown>)[key];
  return item === true
    ? "true"
    : item === false
      ? "false"
      : String(item ?? "false");
}

function DetailItem({
  label,
  value,
  mono = false,
  wide = false,
}: {
  label: string;
  value: string;
  mono?: boolean;
  wide?: boolean;
}) {
  if (!value || value === "-") return null;

  return (
    <div
      className={
        wide ? "tx-detail-item tx-detail-item--wide" : "tx-detail-item"
      }
    >
      <p className="tiny-label">{label}</p>
      <span className={mono ? "mono break-anywhere" : "break-anywhere"}>
        {value}
      </span>
    </div>
  );
}

function splitPublishedFunction(value: string) {
  const parts = value.split("::");
  if (parts.length < 3) {
    return { full: value, functionName: value, modulePath: "" };
  }

  return {
    full: value,
    functionName: parts[parts.length - 1] ?? value,
    modulePath: parts.slice(0, -1).join("::"),
  };
}

function summarizePublishedModules(functions: string[]) {
  const grouped = new Map<string, string[]>();

  for (const item of functions) {
    const split = splitPublishedFunction(item);
    const modulePath = split.modulePath;
    if (!modulePath) continue;
    const bucket = grouped.get(modulePath) ?? [];
    bucket.push(split.functionName);
    grouped.set(modulePath, bucket);
  }

  return Array.from(grouped.entries()).map(([modulePath, names]) => ({
    modulePath,
    functions: names,
    functionCount: names.length,
  }));
}

function PublishedFunctionsList({ functions }: { functions: string[] }) {
  if (functions.length === 0) return null;

  const modules = summarizePublishedModules(functions);

  return (
    <details
      className="object-graph-details tx-published-functions"
      aria-label="Published functions"
    >
      <summary>Published Functions</summary>
      <div className="tx-published-functions__meta">
        <p className="panel-subtitle">
          Functions declared in the published module bytecode.
        </p>
        <div className="tx-published-functions__badges">
          <StatusPill label={`${modules.length || 1} modules`} state="ok" />
          <StatusPill label={`${functions.length} functions`} state="ok" />
        </div>
      </div>
      <div className="tx-published-module-list">
        {modules.map((module) => (
          <div className="tx-published-module-card" key={module.modulePath}>
            <div className="tx-published-module-card__head">
              <div>
                <p className="tiny-label">Module</p>
                <strong className="tx-published-module-card__name mono break-anywhere">
                  {module.modulePath}
                </strong>
              </div>
              <StatusPill
                label={`${module.functionCount} functions`}
                state="ok"
              />
            </div>
            <div className="tx-published-functions__list">
              {module.functions.map((name) => (
                <div
                  className="tx-published-functions__item"
                  key={`${module.modulePath}::${name}`}
                >
                  <p className="tiny-label">Function</p>
                  <strong className="tx-published-functions__name mono">
                    {name}
                  </strong>
                </div>
              ))}
            </div>
          </div>
        ))}
      </div>
    </details>
  );
}

export default function TransactionDetailsModal({
  open,
  loading,
  transaction,
  onClose,
}: {
  open: boolean;
  loading: boolean;
  transaction: unknown;
  onClose: () => void;
}) {
  if (!open) return null;

  const firstTransfer = (() => {
    const list = readArray(transaction, "transfers");
    const entry = list.length > 0 ? list[0] : null;
    if (entry && typeof entry === "object" && !Array.isArray(entry)) {
      return entry as Record<string, unknown>;
    }
    return null;
  })();
  const firstTransferString = (key: string) => {
    if (!firstTransfer) return "";
    const item = firstTransfer[key];
    return typeof item === "string" || typeof item === "number"
      ? String(item)
      : "";
  };
  // No fallback: decimals จาก API เท่านั้น
  const firstTransferDecimals = (() => {
    const raw = firstTransfer?.["transfer_decimals"];
    if (typeof raw === "string" || typeof raw === "number") {
      const text = String(raw).trim();
      if (text) return text;
    }
    return null;
  })();
  const firstTransferAmountFormatted = (() => {
    const raw = firstTransferString("transfer_amount");
    if (!raw) return "";
    return formatBalance(raw, firstTransferDecimals);
  })();
  const firstTransferRecipient = firstTransferString("recipient");
  const firstTransferToken = firstTransferString("transfer_token_type");
  const transferCount = readArray(transaction, "transfers").length;
  const hash = stripHexPrefix(
    readFirstString(transaction, ["hash", "tx_hash"]),
  );
  const status = describeTransactionLifecycle(transaction);
  const senderAddress = readAddress(transaction, "sender_address", "sender");
  const transactionType = readFirstString(
    transaction,
    ["tx_type", "type"],
    "operation",
  ).replace(/_/g, " ");
  const publishedModule = readFirstString(transaction, ["module"]);
  const moduleFunctions = readOptionalArray(transaction, "module_functions");
  const publishedModules = summarizePublishedModules(moduleFunctions);
  const effects = readObject(transaction, "effects");
  const objectInputs = readArrayLength(transaction, "object_inputs");
  const effectObjectChanges = readArrayLength(effects, "object_changes");
  const createdCount = readArrayLength(effects, "created");
  const mutatedCount = readArrayLength(effects, "mutated");
  const deletedCount = readArrayLength(effects, "deleted");
  const transferredCount = readArrayLength(effects, "transferred");
  const graphEdgeCount = readArrayLength(effects, "causal_edges");
  const gasPayment = readObject(transaction, "gas_payment");
  const gasPaymentObjectCount = readArrayLength(gasPayment, "payment_objects");
  const gasPaymentCoinType = readFirstString(gasPayment, ["coin_type"], "-");
  const gasPaymentBudget = readFirstString(gasPayment, ["budget"], "-");
  const gasPaymentPrice = readFirstString(gasPayment, ["price"], "-");
  const gasPaymentVersion = readFirstString(gasPayment, ["price_version"], "-");
  const gasPaymentOwner = readFirstString(gasPayment, ["owner"], "-");
  const gasPaymentObjects = readArray(gasPayment, "payment_objects");
  const gasPaymentRefs = gasPaymentObjects
    .map((item) => {
      const ref =
        typeof item === "object" && item !== null && !Array.isArray(item)
          ? (item as Record<string, unknown>)
          : {};
      const id = readString(ref, "object_id", "");
      const version = readString(ref, "version", "");
      const digest = readString(ref, "digest", "");
      if (!id) return "";
      return [
        id,
        version ? `v${version}` : "",
        digest ? shortHash(digest, 8, 6) : "",
      ]
        .filter(Boolean)
        .join(" · ");
    })
    .filter(Boolean)
    .join(" | ");
  const effectInputObjects = readArray(effects, "input_objects");
  const effectSharedInputs = readArray(effects, "shared_inputs");
  const effectImmutableInputs = readArray(effects, "immutable_inputs");
  const effectGasObjects = readArray(effects, "gas_object_refs");
  const effectObjectChangesList = readArray(effects, "object_changes");
  const effectGraphEdgesList = readArray(effects, "causal_edges");
  const declaredObjectInputs = readArray(transaction, "object_inputs");

  return (
    <div
      className="modal-backdrop"
      role="dialog"
      aria-modal="true"
      aria-label="Transaction details"
    >
      <section className="modal-card">
        <div className="panel-head">
          <div>
            <h2 className="panel-title">Transaction Details</h2>
            <p className="panel-subtitle mono">
              {transaction ? shortHash(hash) : "Loading transaction"}
            </p>
          </div>
          <button
            className="icon-button"
            type="button"
            onClick={onClose}
            aria-label="Close transaction details"
          >
            <svg viewBox="0 0 24 24" fill="none">
              <path d="m6 6 12 12M18 6 6 18" />
            </svg>
          </button>
        </div>
        <div className="modal-body custom-scrollbar">
          {loading ? (
            <EmptyState loading label="Syncing transaction data..." />
          ) : transaction ? (
            <>
              {transferCount > 0 ? (
                <section className="tx-transfer-flow" aria-label="Token transfer summary">
                  <div className="tx-transfer-party">
                    <p className="tiny-label">Sender</p>
                    <strong className="mono break-anywhere">{senderAddress}</strong>
                  </div>
                  <div className="tx-transfer-center">
                    <span className="tx-transfer-center__amount">
                      {firstTransferAmountFormatted || firstTransferString("transfer_amount") || "-"}
                    </span>
                    {firstTransferToken ? (
                      <span className="tx-transfer-center__token mono break-anywhere">
                        {firstTransferToken}
                      </span>
                    ) : null}
                    <span className="tx-transfer-center__line" />
                    <span className="tx-transfer-center__count">
                      {transferCount} transfer{transferCount === 1 ? "" : "s"}
                    </span>
                  </div>
                  <div className="tx-transfer-party tx-transfer-party--recipient">
                    <p className="tiny-label">Recipient</p>
                    <strong className="mono break-anywhere">
                      {firstTransferRecipient || "unknown recipient"}
                    </strong>
                  </div>
                </section>
              ) : null}

              <div className="tx-summary-grid">
                <article className="tx-summary-card">
                  <span className="tx-summary-label">Hash</span>
                  <strong className="tx-summary-value mono">{hash}</strong>
                </article>
                <article className="tx-summary-card">
                  <span className="tx-summary-label">Lifecycle</span>
                  <strong className="tx-summary-value">
                    <StatusPill label={status.label} state={status.state} />
                  </strong>
                </article>
              </div>

              <section
                className="tx-detail-grid"
                aria-label="Transaction fields"
              >
                <DetailItem label="Type" value={transactionType} />
                <DetailItem
                  label="Status Detail"
                  value={
                    status.detail ||
                    readFirstString(transaction, ["status"], "unknown")
                  }
                />
                <DetailItem
                  label="Checkpoint Height"
                  value={readFirstString(transaction, [
                    "checkpoint_height",
                    "block_height",
                    "height",
                  ])}
                  mono
                />
                <DetailItem label="Sender" value={senderAddress} mono wide />
                <DetailItem
                  label="Recipient / Target"
                  value={shortHash(
                    firstTransferString("recipient") ||
                      readFirstString(transaction, ["to", "module"]),
                  )}
                  mono
                  wide
                />
                <DetailItem
                  label="Transfer Token"
                  value={firstTransferString("transfer_token_type")}
                  mono
                  wide
                />
                <DetailItem
                  label="Transfer Amount"
                  value={
                    firstTransferAmountFormatted ||
                    firstTransferString("transfer_amount")
                  }
                  mono
                />
                <DetailItem
                  label="Transfers"
                  value={
                    readArray(transaction, "transfers").length > 0
                      ? readArray(transaction, "transfers")
                          .map((entry) => {
                            const rec =
                              entry &&
                              typeof entry === "object" &&
                              !Array.isArray(entry)
                                ? ((entry as Record<string, unknown>)[
                                    "recipient"
                                  ] ??
                                  (entry as Record<string, unknown>)["to"] ??
                                  "")
                                : "";
                            const rawAmt =
                              entry &&
                              typeof entry === "object" &&
                              !Array.isArray(entry)
                                ? ((entry as Record<string, unknown>)[
                                    "transfer_amount"
                                  ] ?? "")
                                : "";
                            const rawDecRaw =
                              entry &&
                              typeof entry === "object" &&
                              !Array.isArray(entry)
                                ? (entry as Record<string, unknown>)[
                                    "transfer_decimals"
                                  ]
                                : null;
                            const rawDec =
                              rawDecRaw != null &&
                              String(rawDecRaw).trim() !== ""
                                ? String(rawDecRaw)
                                : null;
                            const tok =
                              entry &&
                              typeof entry === "object" &&
                              !Array.isArray(entry)
                                ? ((entry as Record<string, unknown>)[
                                    "transfer_token_type"
                                  ] ?? "")
                                : "";
                            const amt =
                              rawAmt === ""
                                ? ""
                                : formatBalance(rawAmt, rawDec);
                            return `${String(rec)} · ${String(amt)} ${String(tok)}`.trim();
                          })
                          .join(" | ")
                      : "-"
                  }
                  mono
                  wide
                />
                <DetailItem
                  label="Function"
                  value={readFirstString(transaction, ["function"])}
                  mono
                />
                <DetailItem
                  label="Published Module"
                  value={publishedModule}
                  mono
                  wide
                />
                <DetailItem
                  label="Published Package"
                  value={
                    publishedModules.length > 1
                      ? `${publishedModules.length} modules / ${moduleFunctions.length} functions`
                      : "-"
                  }
                  mono
                  wide
                />
                <DetailItem
                  label="Gas Limit"
                  value={readFirstString(transaction, ["gas_limit", "gas"])}
                  mono
                />
                <DetailItem
                  label="Gas Price"
                  value={readFirstString(transaction, ["gas_price"])}
                  mono
                />
                <DetailItem
                  label="Gas Used"
                  value={readFirstString(transaction, ["gas_used"])}
                  mono
                />
                <DetailItem
                  label="Gas Fee Charged"
                  value={formatGasFee(
                    transaction,
                    readFirstString(transaction, ["gas_fee"], ""),
                  )}
                  mono
                />
                <DetailItem
                  label="Gas Coin Type"
                  value={gasPaymentCoinType}
                  mono
                  wide
                />
                <DetailItem label="Gas Budget" value={gasPaymentBudget} mono />
                <DetailItem
                  label="Gas Payment Price"
                  value={gasPaymentPrice}
                  mono
                />
                <DetailItem
                  label="Gas Price Version"
                  value={gasPaymentVersion}
                  mono
                />
                <DetailItem
                  label="Gas Payment Owner"
                  value={gasPaymentOwner}
                  mono
                  wide
                />
                <DetailItem
                  label="Gas Payment Objects"
                  value={
                    gasPaymentRefs ||
                    (gasPaymentObjectCount > 0
                      ? String(gasPaymentObjectCount)
                      : "-")
                  }
                  mono
                  wide
                />
                <DetailItem
                  label="Object Inputs"
                  value={objectInputs > 0 ? String(objectInputs) : "-"}
                  mono
                />
                <DetailItem
                  label="Gas Objects"
                  value={
                    gasPaymentObjectCount > 0
                      ? String(gasPaymentObjectCount)
                      : "-"
                  }
                  mono
                />
                <DetailItem
                  label="Object Changes"
                  value={
                    effectObjectChanges > 0 ? String(effectObjectChanges) : "-"
                  }
                  mono
                />
                <DetailItem
                  label="Graph Edges"
                  value={graphEdgeCount > 0 ? String(graphEdgeCount) : "-"}
                  mono
                />
                <DetailItem
                  label="Previewed"
                  value={readBooleanField(transaction, "previewed")}
                  mono
                />
                <DetailItem
                  label="Submitted"
                  value={readBooleanField(transaction, "submitted")}
                  mono
                />
                <DetailItem
                  label="Committed"
                  value={readBooleanField(transaction, "committed")}
                  mono
                />
                <DetailItem
                  label="Success"
                  value={readBooleanField(transaction, "success")}
                  mono
                />
                <DetailItem
                  label="Effects Summary"
                  value={
                    effectObjectChanges > 0
                      ? `created ${createdCount}, mutated ${mutatedCount}, deleted ${deletedCount}, transferred ${transferredCount}`
                      : "-"
                  }
                  mono
                  wide
                />
                <DetailItem
                  label="Action"
                  value={readFirstString(transaction, ["action"])}
                />
              </section>

              <PublishedFunctionsList functions={moduleFunctions} />

              <ObjectGraphView
                title="Object Graph Timeline"
                subtitle="Execution access sets, object mutations, and causal dependencies for this transaction."
                objectInputs={
                  effectInputObjects.length > 0
                    ? effectInputObjects
                    : declaredObjectInputs
                }
                sharedInputs={effectSharedInputs}
                immutableInputs={effectImmutableInputs}
                gasObjects={
                  effectGasObjects.length > 0
                    ? effectGasObjects
                    : gasPaymentObjects
                }
                objectChanges={effectObjectChangesList}
                graphEdges={effectGraphEdgesList}
              />

              <RawDetails label="Raw transaction JSON" value={transaction} />
            </>
          ) : (
            <EmptyState label="No transaction data found." />
          )}
        </div>
      </section>
    </div>
  );
}
