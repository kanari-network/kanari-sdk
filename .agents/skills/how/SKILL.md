---
name: how
description: Explain how something works in this codebase by exploring code and producing a clear architectural explanation. Optionally critique the architecture for issues.
---

# How

Adapted from Lauren Tan's (@poteto) `how` skill (github.com/poteto/how, MIT).
Explore the codebase to answer "how does X work?" questions. Produce clear
architectural explanations at the level of a senior engineer onboarding onto a
subsystem - enough to build a working mental model, not so much that it reads
like annotated source code.

Two modes:

1. **Explain** (default) - explore the codebase and produce a clear explanation
2. **Critique** - explain first, then spawn multiple independent critics to
   identify architectural issues

## Explain Mode

### Step 1 - Understand the Question and Assess Complexity

Parse what the user is asking about. They might mean a subsystem, a feature
flow, an architectural overview, or a runtime trace.

Identify the scope. If it is ambiguous, make your best guess and state your
interpretation before exploring. Don't ask - explore and let the user redirect
if you are off.

**Assess complexity to decide the approach:**

- **Simple** (a single module, a small utility, a narrow question): skip
  explorer agents; explore and explain in one pass (Step 2b).
- **Complex** (a subsystem spanning multiple files/services, a cross-cutting
  feature, a full architectural overview): spawn parallel explorer agents
  first, then hand off to the explainer (Step 2a).

When in doubt, lean toward the simple path - you can always spawn explorers if
the explainer hits a wall.

### Step 2a - Explore (complex questions only)

Decompose the question into 2-4 parallel exploration angles, each covering a
distinct slice so the explorers do not duplicate work.

Spawn all explorers in a single message using the `subagent` tool with
`agent: "explore"`. Each explorer gets the base prompt from
`references/explorer-prompt.md` plus a specific exploration angle.

Each explorer should:

- Start broad: glob for relevant directories, grep for key types/interfaces
- Follow the thread: from an entry point, trace callers, callees, data flow
- Read the actual code, never guess from file names
- Stop when it can describe the full path from input to output without
  hand-waving
- Note things that are surprising, non-obvious, or easy for a newcomer to get
  wrong

Each explorer returns structured findings: components, flow traced, files
read, non-obvious things, open questions. Overlap is fine - the explainer
reconciles.

Then proceed to Step 3.

### Step 2b - Direct Explain (simple questions)

Spawn a single `subagent` with `agent: "general"` that explores and explains in
one pass, following `references/explainer-prompt.md` for style and output
format (without explorer findings as input).

Proceed to Step 4.

### Step 3 - Synthesize (complex questions only)

Once all explorers return, spawn one `subagent` (`agent: "general"`) to
synthesize findings into one coherent explanation, following
`references/explainer-prompt.md`. The explainer reconciles overlaps, resolves
contradictions, and weaves the slices into a unified picture.

### Step 4 - Present

Take the explainer's output and present it. Light editing for clarity is fine;
do not substantially rewrite - the explainer's communication is the product.

### Output Format

Adapt to the question; not every section is needed every time.

**Overview** - 1-2 paragraphs: what this is, what it does, why it exists.

**Key Concepts** - the important types, services, abstractions, briefly defined.

**How It Works** - the core. The flow step by step, decision points, data
transformations. Prose, with specific files and functions referenced. Diagrams
(mermaid or ASCII) only when they clarify.

**Where Things Live** - a brief map of the files/directories needed to start
working in the area.

**Gotchas** - non-obvious behavior, historical context, sharp edges.

## Critique Mode

Triggered when the user asks for architectural issues, problems, or
improvements - not just understanding.

### Step 1 - Explain First

Run the full explain flow above (Steps 1-4). You need to understand the
architecture before you can critique it.

### Step 2 - Spawn Critics

After the explanation, spawn 3 critics in a single message via the `subagent`
tool (`agent: "general"`). Give each:

1. The explanation from Step 1
2. The relevant file paths
3. The rubric from `references/critique-rubric.md`

Each follows `references/critic-prompt.md`. Vary their emphasis (e.g. one on
data model, one on boundaries and error handling, one on evolution and
complexity) so they are not three copies of the same review.

### Step 3 - Lead Judgment

You are a pragmatic lead, not an aggregator. Categorize findings:

- **Act on** - architectural problems worth fixing now
- **Consider** - real concerns, unclear cost/benefit
- **Noted** - valid, low priority
- **Dismissed** - wrong, missing context, or style preference

Present the explanation first, then the critique verdict below it. The
explanation must stand on its own.
