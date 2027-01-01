import { asArray, asRecord, readString, shortHash } from "./ExplorerUI";
import { useState } from "react";

type ObjectGraphViewProps = {
  title: string;
  subtitle?: string;
  objectInputs?: unknown;
  sharedInputs?: unknown;
  immutableInputs?: unknown;
  gasObjects?: unknown;
  objectChanges?: unknown;
  graphEdges?: unknown;
};

type EdgeGroup = {
  items: unknown[];
  label: string;
  summary: string;
};

function readObjectRef(value: unknown) {
  const record = asRecord(value);
  const nested = record.object_ref;
  const source =
    nested && typeof nested === "object" && !Array.isArray(nested)
      ? asRecord(nested)
      : record;

  return {
    digest: readString(source, "digest", ""),
    objectId: readString(source, "object_id", readString(source, "id", "-")),
    version: readString(source, "version", ""),
  };
}

function readOwnerLabel(value: unknown) {
  const record = asRecord(value);
  const directOwner = record.owner;
  if (typeof directOwner === "string" && directOwner) {
    return `owned by ${shortHash(directOwner, 10, 6)}`;
  }

  const ownerKind = record.owner_kind;
  if (typeof ownerKind === "string" && ownerKind) {
    return ownerKind.replace(/_/g, " ");
  }
  // Current nodes serialize owner_kind as an externally tagged enum object,
  // e.g. {"Shared":{"initial_shared_version":7}} or {"ObjectOwner":"0x..."}.
  if (ownerKind && typeof ownerKind === "object" && !Array.isArray(ownerKind)) {
    const ownerRecord = asRecord(ownerKind);
    if ("AddressOwner" in ownerRecord) return "address owner";
    if ("Shared" in ownerRecord) return "shared";
    if ("Immutable" in ownerRecord) return "immutable";
    const objectOwner = ownerRecord.ObjectOwner;
    if (typeof objectOwner === "string")
      return `owned by object ${shortHash(objectOwner, 10, 6)}`;
  }

  if (
    directOwner &&
    typeof directOwner === "object" &&
    !Array.isArray(directOwner)
  ) {
    const ownerRecord = asRecord(directOwner);
    const addressOwner = ownerRecord.AddressOwner;
    if (typeof addressOwner === "string")
      return `owned by ${shortHash(addressOwner, 10, 6)}`;
    if ("Shared" in ownerRecord) return "shared";
    if ("Immutable" in ownerRecord) return "immutable";
    const objectOwner = ownerRecord.ObjectOwner;
    if (typeof objectOwner === "string")
      return `owned by object ${shortHash(objectOwner, 10, 6)}`;
  }

  return "";
}

function readChangeType(value: unknown) {
  return readString(value, "change_type", "unknown").toLowerCase();
}

function humanizeEnumLabel(value: string) {
  return value
    .replace(/([a-z0-9])([A-Z])/g, "$1 $2")
    .replace(/_/g, " ")
    .trim();
}

function readRelationKey(value: unknown) {
  return readString(value, "relation", "unknown");
}

function readRelationLabel(value: unknown) {
  return humanizeEnumLabel(readRelationKey(value));
}

function readBooleanTag(value: unknown, key: string, label: string) {
  const item = asRecord(value)[key];
  return item === true ? label : "";
}

function classifyEdge(value: unknown) {
  const relation = readRelationKey(value);

  if (relation.startsWith("SharedInput")) {
    return {
      label: "Shared Input Dependencies",
      summary:
        "Shared object inputs that drove downstream create/mutate/delete/transfer effects.",
    };
  }

  if (relation.startsWith("ImmutableInput")) {
    return {
      label: "Immutable Input Dependencies",
      summary:
        "Immutable object reads that still influenced resulting object state transitions.",
    };
  }

  if (relation.startsWith("Input")) {
    return {
      label: "Owned Input Dependencies",
      summary:
        "Owned object inputs connected to the exact changes they caused.",
    };
  }

  if (relation.startsWith("Gas")) {
    return {
      label: "Gas Dependencies",
      summary:
        "Gas payment objects and the objects they funded or mutated during execution.",
    };
  }

  if (relation === "OwnershipTransfer") {
    return {
      label: "Ownership Transfers",
      summary:
        "Explicit ownership moves between previous and next object states.",
    };
  }

  if (relation === "VersionSuccessor" || relation === "Delete") {
    return {
      label: "Version Lineage",
      summary: "Version successors and deletions across the object lifecycle.",
    };
  }

  if (relation === "CallContextCreate") {
    return {
      label: "Call Context Creates",
      summary: "Objects created directly from the execution call context.",
    };
  }

  return {
    label: "Other Dependencies",
    summary: "Additional causal edges reported by transaction effects.",
  };
}

function buildEdgeGroups(edges: unknown[]): EdgeGroup[] {
  const groups = new Map<string, EdgeGroup>();

  edges.forEach((entry) => {
    const group = classifyEdge(entry);
    const existing = groups.get(group.label);
    if (existing) {
      existing.items.push(entry);
      return;
    }

    groups.set(group.label, {
      items: [entry],
      label: group.label,
      summary: group.summary,
    });
  });

  return [...groups.values()];
}

function GraphRefCard({ value }: { value: unknown }) {
  const objectRef = readObjectRef(value);
  const owner = readOwnerLabel(value);
  const mutableTag = readBooleanTag(value, "mutable", "mutable");
  const tags = [owner, mutableTag].filter(Boolean);

  return (
    <article className="graph-ref-card">
      <strong className="mono break-anywhere">{objectRef.objectId}</strong>
      <span className="graph-ref-card__meta">
        v{objectRef.version || "-"}
        {objectRef.digest ? ` | ${shortHash(objectRef.digest, 8, 6)}` : ""}
      </span>
      {tags.length > 0 ? (
        <span className="graph-ref-card__tag">{tags.join(" | ")}</span>
      ) : null}
    </article>
  );
}

function shortMoveType(typeName: string) {
  if (!typeName) return "";
  const main = typeName.split("<")[0] ?? typeName;
  const parts = main.split("::");
  return parts.length >= 2 ? parts.slice(-2).join("::") : main;
}

function GraphChangeCard({ value }: { value: unknown }) {
  const record = asRecord(value);
  const nextRef = readObjectRef(record.object_ref ?? record);
  const prevRef = record.previous_object_ref
    ? readObjectRef(record.previous_object_ref)
    : null;
  const owner = readOwnerLabel(record);
  const previousOwner = readOwnerLabel({ owner: record.previous_owner });
  const typeName = readString(
    record,
    "type_name",
    readString(record, "type", ""),
  );
  const previousVersion = readString(record, "previous_version", "");
  const changeType = readChangeType(record);
  const shortType = shortMoveType(typeName);

  return (
    <article className={`graph-change-card graph-change-card--${changeType}`}>
      <div className="graph-change-card__top">
        <span className="graph-change-card__label">{changeType}</span>
        <span className="mono graph-change-card__version">
          {previousVersion ? `v${previousVersion} -> ` : ""}v
          {nextRef.version || "-"}
        </span>
      </div>
      <strong className="mono break-anywhere">{nextRef.objectId}</strong>
      {shortType ? (
        <span className="graph-change-card__type break-anywhere">
          {shortType}
        </span>
      ) : null}
      {typeName && typeName !== shortType ? (
        <span className="graph-change-card__meta break-anywhere">
          {typeName}
        </span>
      ) : null}
      {prevRef ? (
        <span className="graph-change-card__meta">
          prev v{prevRef.version || "-"}
          {prevRef.digest ? ` | ${shortHash(prevRef.digest, 8, 6)}` : ""}
        </span>
      ) : null}
      {nextRef.digest ? (
        <span className="graph-change-card__meta">
          digest {shortHash(nextRef.digest, 8, 6)}
        </span>
      ) : null}
      {owner || previousOwner ? (
        <span className="graph-change-card__owner">
          {previousOwner ? `${previousOwner} -> ` : ""}
          {owner || "unknown owner"}
        </span>
      ) : null}
    </article>
  );
}

function GraphEdgeRow({ value }: { value: unknown }) {
  const record = asRecord(value);
  const source = readObjectRef(record.source_object_ref);
  const target = readObjectRef(record.target_object_ref);
  const relation = readRelationLabel(record);

  return (
    <div className="graph-edge-row">
      <div className="graph-edge-row__node">
        <p className="tiny-label">Source</p>
        <strong className="mono break-anywhere">{source.objectId}</strong>
        <span className="graph-edge-row__meta">
          v{source.version || "-"}
          {source.digest ? ` | ${shortHash(source.digest, 8, 6)}` : ""}
        </span>
      </div>
      <div className="graph-edge-row__relation">
        <span>{relation}</span>
      </div>
      <div className="graph-edge-row__node">
        <p className="tiny-label">Target</p>
        <strong className="mono break-anywhere">{target.objectId}</strong>
        <span className="graph-edge-row__meta">
          v{target.version || "-"}
          {target.digest ? ` | ${shortHash(target.digest, 8, 6)}` : ""}
        </span>
      </div>
    </div>
  );
}

function sankeyObjectId(value: unknown) {
  const ref = readObjectRef(value);
  return ref.objectId === "-" ? "unknown" : ref.objectId;
}

function sankeyShortId(value: string) {
  if (!value || value === "unknown") return "unknown";
  return value.length > 18
    ? `${value.slice(0, 9)}...${value.slice(-6)}`
    : value;
}

function SankeyGraph({
  lanes,
  changes,
  title,
}: {
  lanes: Array<{ items: unknown[]; label: string }>;
  changes: unknown[];
  title: string;
}) {
  const [activeIndex, setActiveIndex] = useState(0);
  const [zoom, setZoom] = useState(1);
  const [pan, setPan] = useState({ x: 0, y: 0 });
  const sourceItems = lanes
    .flatMap((lane) =>
      lane.items.map((item) => ({
        item,
        label: lane.label,
      })),
    );
  const outputItems = changes;
  const selectedChange = outputItems[activeIndex] ?? outputItems[0];
  const selectedRecord = asRecord(selectedChange);
  const selectedRef = readObjectRef(
    selectedRecord.object_ref ?? selectedRecord,
  );
  const selectedType = readString(
    selectedRecord,
    "type_name",
    readString(selectedRecord, "type", "-"),
  );
  const selectedOwner = readOwnerLabel(selectedRecord);
  const selectedChangeType = readChangeType(selectedChange);
  const selectedChangeLabel = selectedChangeType
    .replace(/_/g, " ")
    .replace(/\b\w/g, (letter) => letter.toUpperCase());

  const rowCount = Math.max(sourceItems.length, outputItems.length, 1);
  const canvasHeight = Math.max(600, rowCount * 58 + 120);
  const sourceHeight = canvasHeight - 80;
  const sourceStep =
    sourceItems.length > 1
      ? sourceHeight / Math.max(sourceItems.length - 1, 1)
      : 260;
  const sourceStart = sourceItems.length > 1 ? 42 : canvasHeight / 2;
  const outputHeight = canvasHeight - 80;
  const outputStep =
    outputItems.length > 1
      ? outputHeight / Math.max(outputItems.length - 1, 1)
      : 260;
  const outputStart = outputItems.length > 1 ? 42 : canvasHeight / 2;
  const changeColor = (change: unknown) => {
    switch (readChangeType(change)) {
      case "created":
        return "#4c84ff";
      case "mutated":
        return "#d58a20";
      case "transferred":
        return "#7b61b4";
      case "deleted":
        return "#c95c66";
      default:
        return "#64748b";
    }
  };
  const viewWidth = 1000 / zoom;
  const viewHeight = canvasHeight / zoom;
  const viewX = 500 - viewWidth / 2 + pan.x;
  const viewY = canvasHeight / 2 - viewHeight / 2 + pan.y;
  const centerY = canvasHeight / 2;

  return (
    <div className="sankey-shell">
      <div className="sankey-canvas" style={{ minHeight: canvasHeight }}>
        <div className="sankey-toolbar" aria-label="Graph zoom controls">
          <button type="button" onClick={() => setZoom((value) => Math.min(2.5, value + 0.25))} aria-label="Zoom in">+</button>
          <button type="button" onClick={() => setZoom((value) => Math.max(0.75, value - 0.25))} aria-label="Zoom out">-</button>
          <button type="button" onClick={() => { setZoom(1); setPan({ x: 0, y: 0 }); }} aria-label="Reset view">
            Reset
          </button>
          <span>{Math.round(zoom * 100)}%</span>
          <button type="button" onClick={() => setPan((value) => ({ ...value, x: value.x - 80 }))} aria-label="Pan left">&larr;</button>
          <button type="button" onClick={() => setPan((value) => ({ ...value, x: value.x + 80 }))} aria-label="Pan right">&rarr;</button>
          <button type="button" onClick={() => setPan((value) => ({ ...value, y: value.y - 60 }))} aria-label="Pan up">&uarr;</button>
          <button type="button" onClick={() => setPan((value) => ({ ...value, y: value.y + 60 }))} aria-label="Pan down">&darr;</button>
        </div>
        <svg
          viewBox={`${viewX} ${viewY} ${viewWidth} ${viewHeight}`}
          role="img"
          aria-label={`${title} object flow`}
          preserveAspectRatio="xMidYMid meet"
          style={{ height: canvasHeight }}
        >
          <text x="58" y="26" className="sankey-column-label">
            Inputs
          </text>
          <text x="470" y="26" className="sankey-column-label">
            Checkpoint
          </text>
          <text x="820" y="26" className="sankey-column-label">
            Outputs
          </text>

          {sourceItems.map((source, index) => {
            const y = sourceStart + index * sourceStep;
            const objectId = sankeyObjectId(source.item);
            const color =
              index % 5 === 0
                ? "#ef7185"
                : index % 5 === 1
                  ? "#69a5ff"
                  : index % 5 === 2
                    ? "#f0b44d"
                    : index % 5 === 3
                      ? "#9b7ee8"
                      : "#79b6a9";
            const path = `M 178 ${y} C 290 ${y}, 390 ${centerY}, 500 ${centerY}`;
            return (
              <g key={`source-${sankeyObjectId(source.item)}-${index}`}>
                <path
                  d={path}
                  fill="none"
                  stroke={color}
                  strokeOpacity="0.72"
                  strokeWidth="4"
                />
                <circle cx="178" cy={y} r="5" fill={color} />
                <text x="58" y={y - 7} className="sankey-object-label">
                  {source.label}
                </text>
                <text x="58" y={y + 10} className="sankey-object-id">
                  {sankeyShortId(objectId)}
                </text>
              </g>
            );
          })}

          <rect
            x="500"
            y={centerY - 56}
            width="92"
            height="112"
            rx="12"
            className="sankey-center"
          />
          <text
            x="546"
            y={centerY - 12}
            textAnchor="middle"
            className="sankey-center-kicker"
          >
            CHECKPOINT
          </text>
          <text
            x="546"
            y={centerY + 18}
            textAnchor="middle"
            className="sankey-center-count"
          >
            {outputItems.length}
          </text>
          <text
            x="546"
            y={centerY + 38}
            textAnchor="middle"
            className="sankey-center-sub"
          >
            outputs
          </text>

          {outputItems.map((change, index) => {
            const y = outputStart + index * outputStep;
            const ref = readObjectRef(asRecord(change).object_ref ?? change);
            const color = changeColor(change);
            const path = `M 592 ${centerY} C 700 ${centerY}, 770 ${y}, 884 ${y}`;
            return (
              <g
                key={`output-${sankeyObjectId(change)}-${index}`}
                className="sankey-output"
                onClick={() => setActiveIndex(index)}
              >
                <path
                  d={path}
                  fill="none"
                  stroke={color}
                  strokeOpacity={activeIndex === index ? 1 : 0.62}
                  strokeWidth={activeIndex === index ? 6 : 4}
                />
                <rect
                  x="884"
                  y={y - 22}
                  width="58"
                  height="44"
                  rx="9"
                  fill={color}
                  fillOpacity="0.18"
                  stroke={color}
                  strokeWidth="1"
                />
                <text
                  x="913"
                  y={y + 5}
                  textAnchor="middle"
                  className="sankey-output-type"
                >
                  {readChangeType(change).slice(0, 3).toUpperCase()}
                </text>
                <text
                  x="826"
                  y={y - 7}
                  textAnchor="end"
                  className="sankey-output-id"
                >
                  {sankeyShortId(ref.objectId)}
                </text>
              </g>
            );
          })}
        </svg>
      </div>

      {selectedChange ? (
        <aside className="sankey-detail">
          <p className="tiny-label">Detail view</p>
          <span
            className={`sankey-detail__badge sankey-detail__badge--${selectedChangeType}`}
          >
            {selectedChangeLabel}
          </span>
          <div className="sankey-detail__section">
            <p className="tiny-label">Object ID</p>
            <strong className="mono break-anywhere">
              {selectedRef.objectId}
            </strong>
          </div>
          <div className="sankey-detail__section">
            <p className="tiny-label">Object type</p>
            <span className="mono break-anywhere">{selectedType}</span>
          </div>
          <div className="sankey-detail__section">
            <p className="tiny-label">Version</p>
            <strong className="mono">v{selectedRef.version || "-"}</strong>
          </div>
          {selectedOwner ? (
            <div className="sankey-detail__section">
              <p className="tiny-label">Owner</p>
              <span className="mono break-anywhere">{selectedOwner}</span>
            </div>
          ) : null}
        </aside>
      ) : null}
    </div>
  );
}

export default function ObjectGraphView({
  title,
  subtitle,
  objectInputs,
  sharedInputs,
  immutableInputs,
  gasObjects,
  objectChanges,
  graphEdges,
}: ObjectGraphViewProps) {
  const lanes = [
    { items: asArray(objectInputs), label: "Owned Inputs" },
    { items: asArray(sharedInputs), label: "Shared Inputs" },
    { items: asArray(immutableInputs), label: "Immutable Inputs" },
    { items: asArray(gasObjects), label: "Gas Objects" },
  ].filter((lane) => lane.items.length > 0);

  const changes = asArray(objectChanges);
  const groupedChanges = [
    {
      items: changes.filter((entry) => readChangeType(entry) === "created"),
      label: "Created",
      summary: "Fresh objects emitted by this execution path.",
    },
    {
      items: changes.filter((entry) => readChangeType(entry) === "mutated"),
      label: "Mutated",
      summary: "Existing objects whose version advanced in place.",
    },
    {
      items: changes.filter((entry) => readChangeType(entry) === "transferred"),
      label: "Transferred",
      summary: "Objects whose ownership moved to a new owner or owner kind.",
    },
    {
      items: changes.filter((entry) => readChangeType(entry) === "deleted"),
      label: "Deleted",
      summary: "Objects removed from the live object set.",
    },
  ].filter((group) => group.items.length > 0);

  const edges = asArray(graphEdges);
  const edgeGroups = buildEdgeGroups(edges);

  if (
    lanes.length === 0 &&
    groupedChanges.length === 0 &&
    edgeGroups.length === 0
  ) {
    return null;
  }

  return (
    <section className="object-graph-panel">
      <div className="panel-head object-graph-panel__head">
        <div>
          <h3 className="panel-title">{title}</h3>
          {subtitle ? <p className="panel-subtitle">{subtitle}</p> : null}
        </div>
      </div>

      <SankeyGraph lanes={lanes} changes={changes} title={title} />

      {lanes.length > 0 ? (
        <div className="graph-lane-list">
          {lanes.map((lane) => (
            <div className="graph-lane" key={lane.label}>
              <div className="graph-lane__head">
                <span className="graph-lane__title">{lane.label}</span>
                <span className="graph-lane__count mono">
                  {lane.items.length}
                </span>
              </div>
              <div className="graph-lane__items">
                {lane.items.map((entry, index) => (
                  <GraphRefCard
                    key={`${lane.label}-${index}-${readObjectRef(entry).objectId}`}
                    value={entry}
                  />
                ))}
              </div>
            </div>
          ))}
        </div>
      ) : null}

      {groupedChanges.length > 0 ? (
        <div className="graph-change-groups">
          {groupedChanges.map((group) => (
            <section className="graph-change-group" key={group.label}>
              <div className="graph-lane__head">
                <span className="graph-lane__title">{group.label}</span>
                <span className="graph-lane__count mono">
                  {group.items.length}
                </span>
              </div>
              <p className="panel-subtitle">{group.summary}</p>
              <div className="graph-change-group__items">
                {group.items.map((entry, index) => (
                  <GraphChangeCard
                    key={`${group.label}-${index}-${readObjectRef(entry).objectId}`}
                    value={entry}
                  />
                ))}
              </div>
            </section>
          ))}
        </div>
      ) : null}

      {edgeGroups.length > 0 ? (
        <div className="graph-change-groups">
          {edgeGroups.map((group) => (
            <section className="graph-change-group" key={group.label}>
              <div className="graph-lane__head">
                <span className="graph-lane__title">{group.label}</span>
                <span className="graph-lane__count mono">
                  {group.items.length}
                </span>
              </div>
              <p className="panel-subtitle">{group.summary}</p>
              <div className="graph-edge-list__items">
                {group.items.map((entry, index) => (
                  <GraphEdgeRow
                    key={`edge-${group.label}-${index}-${readObjectRef(asRecord(entry).source_object_ref).objectId}`}
                    value={entry}
                  />
                ))}
              </div>
            </section>
          ))}
        </div>
      ) : null}
    </section>
  );
}
