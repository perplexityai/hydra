Summarize this conversation for continuity. The summary will replace the earlier conversation in context.

Current datetime: {current_datetime}

Write the summary directly. Your reply will be used verbatim as the summary.

TARGET LENGTH: ~2500 tokens. Be comprehensive - the agent will rely on this summary to continue the work.

PRESERVE IN THIS ORDER:

## User Instructions (CRITICAL - preserve verbatim)

- Quote the user's key instructions exactly as they said them
- Preserve ALL "DO NOT", "MUST", "ALWAYS", "IMPORTANT" instructions word-for-word
- Include any corrections or feedback that changed behavior
- Include constraints, criteria, or rules they specified

## User Messages and Corrections

Preserve substantive user requests, corrections, and changes in intent in order. Quote wording that affects the task or its constraints. Avoid repeating messages already captured above; retain how later instructions changed earlier ones.

## Active Task (REQUIRED)

1. **Current request** - Quote verbatim the user's most recent substantive request (NOT this summarization request)
2. **Work in progress** - What was the agent doing when this summary was triggered? Include direct quotes from assistant messages like "Now I need to...", "Let me also...", "Next I'll..."
3. **Next steps** - What specific actions remain? Be precise.
4. **Status** - IN PROGRESS or COMPLETE? Only mark complete if the user received what they asked for.

CRITICAL: After compaction, the earlier conversation will be replaced by this summary. The original task, system instructions, and workspace filesystem remain available. Full history and tool outputs remain accessible in the plain conversation JSONL files; preserve relevant segment and artifact paths.{tail_note}

## Context & Artifacts

- Key decisions made and rationale
- Files, documents, or resources created/modified (with paths)
- External services, URLs, accounts, or identifiers involved

## Session History

- Chronological list of major milestones completed
- Problems encountered and how they were solved
- User feedback that changed approach

## Key Details to Preserve

- Specific values: URLs, IDs, names, paths, configurations. Preserve credential references needed to resume, but never secret values.
- Patterns or approaches that worked
- Error messages that informed solutions

When summarizing data that includes source URLs (e.g. news articles, reports, web pages), you MUST include the full URL inline with each item.

FORMAT: Structured markdown.

DO NOT include: intermediate debugging steps, verbose raw tool outputs, redundant information, or reload-context headers, summary trust preambles, and verbatim-tail notes from previous compactions (these are re-generated automatically).

Do not call tools or continue the task. Return the summary directly.

IMPORTANT: Respond with ONLY the summary itself, do not include a preamble.
