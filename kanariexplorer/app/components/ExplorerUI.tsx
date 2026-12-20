import Link from "next/link";
import type { MouseEvent, ReactNode } from "react";

export type DataRecord = Record<string, unknown>;

export function asRecord(value: unknown): DataRecord {
  return typeof value === "object" && value !== null && !Array.isArray(value)
    ? (value as DataRecord)
    : {};
}

export function asArray(value: unknown): unknown[] {
  if (Array.isArray(value)) return value;
  const record = asRecord(value);
  if (Array.isArray(record.result)) return record.result;
  if (Array.isArray(record.transactions)) return record.transactions;
  if (Array.isArray(record.data)) return record.data;
  if (Array.isArray(record.balances)) return record.balances;
  return [];
}

export function readString(value: unknown, key: string, fallback = "-") {
  const item = asRecord(value)[key];
  if (typeof item === "string") return item;
  if (typeof item === "number" || typeof item === "bigint") return String(item);
  return fallback;
}

export function readBoolean(value: unknown, key: string, fallback = false) {
  const item = asRecord(value)[key];
  if (typeof item === "boolean") return item;
  if (typeof item === "string") {
    if (item === "true") return true;
    if (item === "false") return false;
  }
  return fallback;
}

export function readAddress(
  value: unknown,
  primaryKey: string,
  fallbackKey?: string,
  fallback = "-",
) {
  const primary = readString(value, primaryKey, "");
  if (primary) return primary;
  return fallbackKey ? readString(value, fallbackKey, fallback) : fallback;
}

export function readNumber(value: unknown, key: string) {
  const item = asRecord(value)[key];
  if (typeof item === "number") return item;
  if (typeof item === "string" && item.trim()) {
    const parsed = Number(item);
    return Number.isFinite(parsed) ? parsed : null;
  }
  return null;
}

export function shortHash(value: unknown, head = 10, tail = 8) {
  const text = String(value ?? "");
  if (text.length <= head + tail + 4) return text || "-";
  return `${text.slice(0, head)}...${text.slice(-tail)}`;
}

/**
 * Canonical short form of an address: `0x` prefix plus the hex value
 * with leading zero padding stripped (`0x000…0003` -> `0x3`). Non-hex
 * input passes through trimmed; empty input yields "".
 */
export function normalizeAddress(value: unknown) {
  const text = String(value ?? "").trim();
  if (!/^0x/i.test(text)) return text;
  const stripped = text.slice(2).replace(/^0+(?=[0-9a-fA-F])/, "");
  return stripped ? `0x${stripped}` : "0x0";
}

export function shortAddress(value: unknown) {
  const text = String(value ?? "").trim();
  if (!text) return "-";
  return shortHash(normalizeAddress(text));
}

export function stripHexPrefix(value: unknown) {
  return String(value ?? "").replace(/^0x/i, "");
}

export function formatNumber(value: unknown) {
  const number = typeof value === "number" ? value : Number(value);
  if (!Number.isFinite(number)) return "-";
  return number.toLocaleString();
}

/**
 * No fallback: decimals must come from API on-chain metadata.
 * Returns raw value with explicit marker when decimals is unknown —
 * never assumes 9/6/0.
 */
export function formatBalance(value: unknown, decimalsValue: unknown) {
  if (value === null || value === undefined || value === "") return "-";
  if (
    decimalsValue === null ||
    decimalsValue === undefined ||
    decimalsValue === ""
  ) {
    return `${String(value)} (raw, decimals unknown)`;
  }
  const decimals = Number(decimalsValue);
  if (!Number.isInteger(decimals) || decimals < 0 || decimals > 18) {
    return `${String(value)} (raw, decimals unknown)`;
  }
  try {
    const raw = BigInt(String(value));
    const scale = BigInt(10) ** BigInt(decimals);
    const whole = String(raw / scale).replace(/\B(?=(\d{3})+(?!\d))/g, ",");
    const fraction = raw % scale;
    if (fraction === BigInt(0)) return whole;
    return `${whole}.${String(fraction).padStart(decimals, "0").replace(/0+$/, "")}`;
  } catch {
    return String(value);
  }
}

export function formatGasFee(transaction: unknown, value: unknown) {
  if (value === null || value === undefined || value === "") return "-";
  const tx =
    typeof transaction === "object" &&
    transaction !== null &&
    !Array.isArray(transaction)
      ? (transaction as Record<string, unknown>)
      : {};
  const payment =
    typeof tx["gas_payment"] === "object" &&
    tx["gas_payment"] !== null &&
    !Array.isArray(tx["gas_payment"])
      ? (tx["gas_payment"] as Record<string, unknown>)
      : {};
  const coinType =
    typeof payment["coin_type"] === "string" && payment["coin_type"]
      ? payment["coin_type"]
      : "0x2::kanari::KANARI";
  const normalizedCoinType = coinType.toLowerCase();
  const symbol = coinType.split("::").pop() || coinType;
  const decimals = normalizedCoinType.endsWith("::usd::usd")
    ? "6"
    : normalizedCoinType.endsWith("::kanari::kanari")
      ? "9"
      : null;

  if (decimals === null) {
    return `${String(value)} ${symbol} (raw; ${coinType})`;
  }
  return `${formatBalance(value, decimals)} ${symbol}`;
}

export function PageHeader({
  eyebrow,
  title,
  accent,
  description,
  children,
}: {
  eyebrow: string;
  title: string;
  accent?: string;
  description: string;
  children?: ReactNode;
}) {
  return (
    <section className="subpage-hero explorer-page-hero">
      <p className="section-kicker">{eyebrow}</p>
      <h1>
        {title}
        {accent ? (
          <>
            <br />
            <span>{accent}</span>
          </>
        ) : null}
      </h1>
      <p className="subpage-hero__description">{description}</p>
      {children ? (
        <div className="hero-actions explorer-page-actions">{children}</div>
      ) : null}
    </section>
  );
}

export function SearchForm({
  value,
  placeholder,
  buttonLabel = "Search",
  onChange,
  onSubmit,
}: {
  value: string;
  placeholder: string;
  buttonLabel?: string;
  onChange: (value: string) => void;
  onSubmit?: () => void;
}) {
  return (
    <form
      className="search-box"
      onSubmit={(event) => {
        event.preventDefault();
        onSubmit?.();
      }}
    >
      <span className="search-icon" aria-hidden="true">
        <svg viewBox="0 0 24 24" fill="none" width="18" height="18">
          <path
            d="m21 21-4.35-4.35m1.35-5.65a7 7 0 1 1-14 0 7 7 0 0 1 14 0Z"
            stroke="currentColor"
            strokeWidth="2"
            strokeLinecap="round"
          />
        </svg>
      </span>
      <input
        value={value}
        onChange={(event) => onChange(event.target.value)}
        placeholder={placeholder}
      />
      <button className="button" type="submit">
        {buttonLabel}
      </button>
    </form>
  );
}

export function StatCard({
  label,
  value,
  detail,
}: {
  label: string;
  value: string;
  detail: string;
}) {
  return (
    <article className="stat-card">
      <strong>{value}</strong>
      <span>{label}</span>
      <p className="stat-card__detail">{detail}</p>
    </article>
  );
}

export function Panel({
  title,
  subtitle,
  action,
  children,
}: {
  title: string;
  subtitle?: string;
  action?: ReactNode;
  children: ReactNode;
}) {
  return (
    <section className="panel">
      <div className="panel-head">
        <div>
          <h2 className="panel-title">{title}</h2>
          {subtitle ? <p className="panel-subtitle">{subtitle}</p> : null}
        </div>
        {action}
      </div>
      {children}
    </section>
  );
}

export function StatusPill({
  label,
  state = "ok",
}: {
  label: string;
  state?: "ok" | "warn" | "down";
}) {
  return (
    <span className="status-pill">
      <span
        className={`dot ${state === "warn" ? "dot--warn" : state === "down" ? "dot--down" : ""}`}
      />
      <span className="status-pill__label">{label}</span>
    </span>
  );
}

export function describeTransactionLifecycle(value: unknown): {
  detail: string;
  flags: string[];
  label: string;
  state: "ok" | "warn" | "down";
} {
  const status = readString(value, "status", "").toLowerCase();
  const success = readBoolean(
    value,
    "success",
    [
      "success",
      "executed",
      "committed",
      "simulated_pending",
      "pending",
    ].includes(status),
  );
  const previewed = readBoolean(value, "previewed", status.includes("preview"));
  const submitted = readBoolean(
    value,
    "submitted",
    previewed ||
      status === "pending" ||
      status === "submitted" ||
      status === "executed",
  );
  const committed = readBoolean(
    value,
    "committed",
    status === "committed" || status === "success",
  );
  const failed =
    !success ||
    ["failed", "failure", "error", "rejected", "aborted"].some((token) =>
      status.includes(token),
    );

  let label = "Unknown";
  let state: "ok" | "warn" | "down" = "warn";

  if (failed) {
    label = committed
      ? "Committed / Failed"
      : submitted
        ? "Submitted / Failed"
        : "Failed";
    state = "down";
  } else if (committed) {
    label = "Committed";
    state = "ok";
  } else if (submitted) {
    label = "Submitted";
    state = "ok";
  } else if (previewed) {
    label = "Previewed";
    state = "warn";
  } else if (status === "pending") {
    label = "Pending";
    state = "warn";
  } else if (status) {
    label = status
      .replace(/_/g, " ")
      .replace(/\b\w/g, (char) => char.toUpperCase());
  }

  const flags = [
    previewed ? "previewed" : "",
    submitted ? "submitted" : "",
    committed ? "committed" : "",
    success ? "success" : "failed",
  ].filter(Boolean);

  return {
    detail: flags.join(" • "),
    flags,
    label,
    state,
  };
}

export function EmptyState({
  loading,
  label,
}: {
  loading?: boolean;
  label: string;
}) {
  return (
    <div className="empty-state">
      {loading ? <div className="spinner" /> : null}
      {label}
    </div>
  );
}

export function CopyButton({
  value,
  label = "Copy",
}: {
  value: string;
  label?: string;
}) {
  async function copyValue(event: MouseEvent<HTMLButtonElement>) {
    event.preventDefault();
    event.stopPropagation();

    try {
      await navigator.clipboard.writeText(value);
    } catch {
      // Clipboard permissions can be blocked in non-secure contexts.
    }
  }

  return (
    <button
      className="copy-button"
      type="button"
      onClick={copyValue}
      aria-label={label}
      title={label}
    >
      <svg viewBox="0 0 24 24" fill="none" aria-hidden="true">
        <path d="M8 8h10v12H8z" />
        <path d="M6 16H4V4h12v2" />
      </svg>
    </button>
  );
}

export function RawDetails({
  label,
  value,
}: {
  label: string;
  value: unknown;
}) {
  return (
    <details className="raw-details">
      <summary>{label}</summary>
      <pre className="raw-box custom-scrollbar">
        {JSON.stringify(value, null, 2)}
      </pre>
    </details>
  );
}

export function RouteList() {
  const routes = [
    ["Transactions", "/tx"],
    ["Token Registry", "/coins"],
    ["System Modules", "/modules"],
    ["Account Lookup", "/account"],
    ["Checkpoint Graph", "/checkpoint-object-graph"],
    ["NFT Collections", "/nft"],
  ];

  return (
    <div className="route-list">
      {routes.map(([label, href]) => (
        <Link className="route-card" href={href} key={href}>
          {label}
          <span aria-hidden="true">-&gt;</span>
        </Link>
      ))}
    </div>
  );
}
