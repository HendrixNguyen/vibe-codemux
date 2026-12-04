# AFM-7 · AgentFleet Ticket Table reference

Open [`index.html`](index.html) directly in a browser. No server, network, Rust build, or Node install is needed to preview it. The prototype embeds compiled Tailwind CSS and uses simulated tickets, terminal output, and diffs. It does not connect to the daemon, run commands, or modify Git.

## Try it

1. At a desktop width, confirm the 48px header, 28px footer, and 45% table / 55% drawer. Below 768px the table opens first and the drawer takes the full workspace when a ticket is selected. **Back to tickets** restores the selected row and scroll position. The four collapsible lanes appear in priority order: Needs You, In Review, Working, Ready to Merge.
2. Select a ticket to change the terminal and Git diff. Select another diff file in `T-104`. Toggle Split View, Terminal, and Git Diff; close the drawer and reopen it with a ticket row or `Enter`.
3. On `T-104`, try **Reject** and **Reply**. Both add a simulated update to its terminal; the ticket remains in **Needs You**. The drawer shows the exact pending command next to the primary **Approve** button. Approval moves the ticket to **In Review**. Use **Send Critique to Agent** in the diff pane to add a simulated critique.
4. Open **New Ticket** and choose one of the five harnesses (including OpenCode), mode, optional parent, and a prompt. A local **Working** ticket appears. Try **Run Verify** → **Simulate failure** → **Reply** → **Retry verify** → **Mark verified** → **Merge & Prune**. A failed check remains in **In Review** until retried so the prototype retains four priority lanes. **Abort ticket** offers a separate confirmed exit from the active queue. No agent, verification command, or Git operation actually runs.
5. Use the **Lane filter** or `j`/`k` to navigate. `Ctrl+K` finds tickets across all workspaces, jumps to a workspace directly, or opens a New Ticket form with a harness preselected. Press `1`/`2`/`3` to switch layouts. Click the terminal or press `i` to enter simulated PTY mode. Try `help`, `status`, or `echo <text>`; no shell executes the input. `Ctrl+Space` or `Ctrl+\` exits. Select **Keys** in the footer for the shortcut reference at any width.
6. Open **Agent usage** (always visible at desktop widths of 1280px or more) to inspect the lead agent and its workers. Each card shows total, input, and output tokens plus an estimated USD cost; selecting a card opens its ticket. The 45/55 layout applies to the space left of the sidebar. The estimate is `(input tokens × input rate + output tokens × output rate) / 1,000,000`. Counts and rates are simulated, not provider prices or actual charges. **Context usage** is a separate snapshot of used tokens versus the simulated window limit. It shows a percentage and flags usage at or above 80%.
7. On desktop, the table, drawer, and docked usage sidebar scroll independently. Drag either vertical divider to resize the panes, or focus a divider and use the arrow keys. Double-click a divider (or press `Enter` while focused) to reset it. The browser remembers the widths when local storage is available.
8. Use **Workspace** above the table to switch between `optisigns/sports-feed-service` and `optisigns/control-plane`. Use **+ Workspace** to enter a name, repository, and base branch (default: `main`). The new workspace opens with an empty queue and no agent usage. Select **Create first ticket** to continue the demo. No repository is opened or created.
9. Use **Manage** beside the workspace selector to edit its name, repository, and branch or delete it after confirmation. Deleting the last workspace is disabled. Workspace changes, tickets, and selections last for the current session. Open **Demo guide** for a walkthrough, or choose **Reset demo data** to restore the fixtures without resetting pane widths.

## Dioxus handoff

Source: [AFM-7](https://www.notion.so/42678aa5359781149ca1c65b6aee0dfa) and [UI/UX Specification §6](https://docs.google.com/document/d/1yTB-qvrlHoeDkYRkzw1cp1cLel1nFwry/edit). The semantic HTML and Tailwind class strings are the `rsx!` reference. Map the marked regions to `TopCommandHeader`, `FleetTicketTable`, `InspectionDrawer`, and `StatusFooterBar`; replace the seeded tickets and JavaScript state with Dioxus signals. The embedded stylesheet is generated with Tailwind CSS 3.4.19. When updating classes, compile `@tailwind base;` and `@tailwind utilities;` with `tailwindcss@3.4.19 --content ./docs/ui-prototype/index.html --minify` and replace only the stylesheet between the marked comments.

## UI/UX review

A separate, read-only UX reviewer audited captures at 1440, 768, and 375px. The review found that equal-weight decision buttons and a distant permission prompt slowed triage, shortcuts disappeared at tablet width, and the stacked mobile drawer clipped both content and ticket titles. The update puts the precise command beside a primary approval button, adds a keyboard-accessible shortcut dialog, and gives mobile inspection a full workspace with a back action and wrapping title. Desktop sizing, Dark Carbon tokens, and existing workflows are unchanged.

## Browser verification

The browser tooling is isolated in this directory and pinned by [`package-lock.json`](package-lock.json). With Node 24.11.1, run:

```sh
cd docs/ui-prototype
npm ci
npx playwright install chromium
npm run test:config
npm run smoke
```

On a fresh Ubuntu machine, use `npx playwright install --with-deps chromium` so Playwright also installs Chromium's system libraries. Set `CHROMIUM_PATH` to use an existing Chromium executable, or `SCREENSHOT_PATH` to save the desktop viewport capture. The smoke test opens the local `file://` prototype and aborts any HTTP or HTTPS request.

[`Prototype browser smoke`](../../.github/workflows/browser-smoke.yml) runs the same pinned install, Chromium smoke suite, and axe checks on Ubuntu for pull requests and `main` pushes that change this prototype or the browser workflow. Unrelated Rust-only changes do not trigger this workflow. Assertion failures, browser errors, unexpected network requests, and axe violations are printed by `smoke.cjs` and fail the job.

- **RED `7d0a708`:** Chromium reported `ERR_FILE_NOT_FOUND` before the prototype existed.
- **GREEN:** Chromium verified the Dark Carbon canvas and terminal colors, 48px/28px chrome, 45/55 and 55/45 splits, ticket and file selection, all drawer layouts, keyboard mode changes, approval transition, collapsible lanes, new ticket modal, and command palette. No horizontal page overflow at 1440px, 768px, or 375px; no console errors or network requests. Axe found no violations in the desktop board/drawer, new-ticket and create-workspace dialogs, tablet shortcut dialog, or mobile inspection drawer states tested. The sidebar checks cover cost totals, context usage and near-limit warnings, parent labels, linked selection, and smaller-screen open and close. The smoke test also verifies keyboard and pointer resizing, restored widths after reload, isolated workspace switching, workspace creation with duplicate-name validation, edit and confirmed deletion, the first-ticket flow, OpenCode selection, lane filtering, cross-workspace search and harness actions, safe terminal input, the failure/retry/abort paths, and reset to defaults.
- No screenshot baseline or manual screen-reader pass; the automated check is not a full accessibility or visual-regression audit.
