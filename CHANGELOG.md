# Changelog

All notable public changes to EaW Localisation Hub are recorded here. The Windows UI and packages use the same beta version format starting with `0.8.9-beta.4`.

## 0.8.9-beta.7 – Unreleased

- Keep unrelated translations when a Git update adds or removes repeated localisation keys. When the layout and repeated lines on one side still match the base, only competing edits need a decision. Existing whole-file conflicts still require review.
- In Review, show which keys changed in count, let translators copy their personal text and ask for confirmation before choosing an entire file. Stop showing line 1 for personal keys missing from both Git and the shared document.

## 0.8.9-beta.6

- Show the shared document, reservations, discussions, history and participants as soon as the initial sync arrives. Editing and local file writes wait for Git verification and initial disk reconciliation.
- Open saved documents while the server checks Git in the background. Compress document traffic and reuse text the Agent already has when sending personal versions.

## 0.8.9-beta.5

- Add a CLI for AI agents with disabled, read-only and read/write modes in Desktop Agent settings. Agents can read documents, discussions, history, tickets and reservations within account permissions. Read/write mode also supports comments, replies, edit proposals and reservations.

## 0.8.9-beta.4

- Close Review when a Hub session expires or is revoked. Keep local editing available when Hub is unreachable and the session has not been rejected. Reject expired or revoked sessions on the server and reload Windows credentials after signing in again.
- Add DeepSeek and Kimi as opt-in spelling and grammar providers. Provider API keys stay in Desktop Agent memory until it exits.
- Skip damaged room metadata during server startup and account anonymisation. Start saving dirty rooms even during continuous edits, retry failed saves and sync temporary state files before replacing the previous versions.
- Recheck invitation revocation after password hashing and preserve external edits during key replacement and rollback.
- Preserve unchanged CRDT text during Git refreshes, ticket operations and history restores so delayed edits can keep their anchors.
- Let the operating system assign a free local Review port when its saved port is occupied or reserved.
- Lock each Agent state directory before startup so a blocked Agent keeps exclusive access and a forced exit releases the lock.
- Verify the local Agent before opening Review, keep its origin fixed, and pass signed English-original requests between windows without sharing the Review token. Report success once the requested original loads. Block downloads and external navigation. Open the recovery-code save dialog after the server has issued the code. Windows Setup requires WebView2 Runtime 114.0.1823.32 or later.
- Harden the server's document socket: a malformed request id can no longer end the server process, a failed reply no longer stalls later messages, and frames queued behind a busy room are capped in memory per socket and across the server.
- Keep author names with `$` sequences from corrupting saved history, never write a history file larger than the server will load, and set an unreadable history aside (keeping only the newest copy) so its room still opens. History now records texts up to the room size limit.
- Measure room metadata in the exact form it is saved, check the budget when resolving a discussion, reject reservation ranges containing keys longer than 256 bytes and drop such keys from older saved data, recheck write access after audit logging, refuse history restores over unrecorded newer edits, and reject Yjs updates that add new root types other than the document text.

- The Windows updater recognizes release tags such as `v0.8.9F3` and installs the newest release with a complete installer and checksum in one step.
- Use `0.8.9-beta.4` in the interface and artifact names. Install this release manually on clients that still use F-style installer names.
- Update checks, downloads and installation can be cancelled. After a successful update, the updater opens Agent settings for a manual start.

## 0.8.9F3

- Review adds opt-in Russian and English spelling and grammar checking with GPT-6 Luna via a personal Codex account. English article corrections require a clear local error. Background checks batch fully visible edited sentences after 15 seconds without edits, reuse recent results and continue the same Codex conversation within a bounded context.
- Windows Setup offers optional per-user installation of Codex CLI through WinGet for Review proofreading.

## 0.8.9F2 – 2026-11-06

- Review groups reservations by assignee and lets users expand or collapse each participant’s list.

## 0.8.9F1 – 2026-10-26

- Compose comments and replies inline in the discussion panel; keep working in the file and return to an unsent draft. Send explicitly with the button or Ctrl+Enter.
- Keep local drafts across tab reloads, scoped by account, server, repository, branch, file and ticket. Anchor new drafts to Yjs positions so preceding text edits preserve their location.
- Let authors edit their messages and delete individual replies; let admins and senior translators delete replies for moderation. Preserve message authorship and creation time, mark edits, and reject stale revisions without dropping draft text.
- Confirm sends and changes only after server persistence. Correlate acknowledgements with the requesting window, retain drafts on errors or lost acknowledgements, and use stable IDs for safe retries. Persist deletion tombstones to prevent delayed reply replay.
- Add Russian/English controls and negotiate the optional discussionUpdates capability. Update both client and server to enable these features; EHSP remains 21.
- Keep compacted deletion IDs durably so late retries cannot restore removed replies; retain the limit of 100 live messages and bound deletion history without dropping old IDs.
- Persist message migration bases for branch merge retries. Apply source-only changes and preserve target-only changes. On divergent edits, or legacy copies without a provable base, keep the target message and add the source version beside it, so the branch migration still completes.
- Preserve excess valid deletion IDs in server-only recovery metadata instead of truncating them. Keep the affected discussion readable and block new replies until repaired; other discussions remain writable.
- Put conflicting versions and new branch replies in an anchored overflow discussion when the original already has 100 live messages or a damaged deletion ledger; neither stops the branch migration. Retries apply later branch edits and deletions to moved replies without restoring copies that users deleted. Persist transfer receipts so retries do not recreate deleted copies or deleted overflow discussions. Respect room quotas and log successful conflict preservation only after persistence.
- Label preserved conflict copies as transferred versions in Review.
- Cancel pending account preflight when Agent is stopped, the server changes or a different session is saved; ignore late callbacks from a cancelled start. Report completed logout and password-change requests for their original server after an address change without applying stale account or credential callbacks.
- Keep the Desktop Agent window responsive while the server is unavailable: run health and account requests in the background, bound header/body waits, cancel requests on exit or server changes, and distinguish an unknown token state from a confirmed authorization refusal. Start Agent locally without waiting for the server and open Review through a separate launcher process.
- Bound Agent HTTP requests and WebSocket handshake/sync/heartbeat waits. Time out stalls rather than slow transfers: body and WebSocket limits restart on every received byte, and ticket writes wait up to 120 seconds for the server. Reconnect stalled document connections with backoff, retain unconfirmed local changes, and cancel account requests on shutdown. Never automatically retry account mutations whose outcome is unknown.

## 0.8.8F11 – 2026-10-22

- Security: require Node.js 22.23.4, 24.22.1 or 26.12.1 (or newer patches in the same supported major) to block the compromised eMudhra intermediate CA keys. Verify the actual runtime before packaging, after copying it, and before building the installer.
- Pin the server base to Node.js 22.23.4, refresh its CA package and request a fresh base on online deployment. Offline builds require the new runtime/CA baseline and recheck the inherited Node binary.
- Preserve local Compose override files during server updates and rollback, including custom CA mounts and runtime trust settings. Exclude those files from source and deployment packages.
- Update the pinned DOMPurify dependency to 3.4.17 for the published sanitizer security fixes used by Monaco.
- Add isolated deployment regressions for retained TLS configuration, rollback on an unsafe offline image, and reuse of a safe image. EHSP remains 21.

## 0.8.8F10

- Fix repository auto-update staying blocked after a ticket is deleted: the Agent checkpoints all locally changed ticket text (including previously sent but unconfirmed edits) and writes a readable recovery copy. It awaits the synced copy before retiring the exact retry checkpoint; write failures retain the checkpoint and report an error, and newer checkpoints are never deleted. Only unconfirmed buffers of documents in the current branch of this repository and server block an update; buffers of tickets, other branches, repositories or servers are left in place and ignored.
- Deleting your own ticket, or removing a file from it, through the Agent no longer leaves a recovery copy and a notice each time; a ticket removed by someone else still does. Removal intent is scoped to each open document and its expected close reason, consumed on room closure, and withdrawn independently on request failure. Keeping or adding a file never marks it for removal. Failed buffer deletion retains recovery state and reports an error instead of escaping the WebSocket close handler. An edit that reaches the Agent after the deletion checkpoint now replaces the same recovery copy atomically instead of being dropped.
- Stop reporting «waiting for the server to confirm Review changes» while the real blocker is something else: repository sync now waits for the HEAD poll that runs on the same three-second period instead of treating its in-flight flag as a blocker.
- Index scripted localisation correctly when the repository is addressed through an alias such as an 8.3 short path or a junction (this failed on the CI runner).

## 0.8.8F9

- Edit existing reservations in place from Review: change assignee/comment and explicitly replace the selected range without deleting the reservation or changing its ID/creator. Agent and server negotiate support, validate CRDT ranges, persist revisions, reject stale/deleted updates and confirm saves. Preserve draft input on failure and protect open reservation forms from automatic workspace sleep. Keep existing document permissions and record updates in the audit log.
- Prepare F9 application, package, Windows and development-tool metadata. Keep EHSP protocol version 21 unchanged; no installer/deployer build or publication is included.
- Diagnose missing colons and invalid ASCII key names while recovering subsequent editor lines. Match researched loader escapes: accept `\N`/`\T`, flag `\r`, and suppress cascading missing-reference hints after primary loader syntax failures.
- Inspect local file bytes through an authenticated, path-contained Agent endpoint for UTF-8 BOM and invalid UTF-8. Keep disk diagnostics distinct from the BOM-less editing buffer, size-limit reads and throttle them outside the typing loop. Never rewrite files as part of analysis.
- Separate repository key inventories by language, invalidate unchanged-union snapshots when language membership changes, and disable negative conclusions for incomplete inventories. Index scripted localisation declarations structurally and offer conservative likely-typo hints using real names and optional installed documentation, without treating that catalogue as an exhaustive getter whitelist.
- Extend paired RU/EN audit with advisory technical-insertion multiplicities and formatter differences. Ignore insertion order, retain existing structural/key status and invalidate old audit caches. Expose a technical-insertions filter and RU/EN diagnostic translations.
- Handle parameterised `£$ICON$£` icons and balanced conditional expressions, remove the lowercase-after-percent heuristic, check separated percent repetitions and malformed precision dots, and make isolated colour-balance hints informational. Detect direct local-reference cycles without conflating them with scripted recursion or runtime parameters.
- Repair the GitHub Actions workflow: an empty checkout `with:` left after the F5 submodule removal made every run since F5 fail without jobs. Guard workflow mappings in the publication test.
- Log rejected reservation updates, keep protocol-limit errors closing the socket and report an applied save as saved even when its completion audit record fails.
- Share one browser-safe localisation key reader between Review, Agent and server reservation ranges.
- Send each indexed key once, per language; files without a detectable language are not indexed. Detect index changes from input file stamps instead of serialising the whole inventory, cache the optional HOI4 getter documentation, and never treat a language missing from the inventory as proof of missing keys.
- Translate syntax diagnostics by catalogue template and arguments instead of reverse-matching formatted Russian text.
- Use the Windows system `tar.exe` for deployer and WebView2 SDK archives so GNU tar from Git for Windows cannot misread drive letters.
- Measure coordinator size budgets in non-whitespace characters instead of lines; extract server-message handling, collaboration-state updates and side-panel list rows instead of packing statements. Rewrite ARCHITECTURE.md as a description of the current system and normalise working-tree line endings with explicit `.gitattributes` rules.
- Keep materialisation and suggestion editing unchanged. Full typed/runtime getter validation, gameplay-object `loc_check_*` audits and game/DLC/mod overlay modelling are not implemented by these conservative checks.

## 0.8.8F8

- Standardise authored interface and documentation punctuation on U+2013 en dashes and «guillemets» in both Russian and English. Keep apostrophes, code/YAML syntax and interpolated user/document text unchanged.
- Redesign Review as a compact editor workbench: File/Edit/View/Git menus, a focused editing toolbar, a bottom connection/cursor status bar and collapsible collaboration/discussion panels. Keep shared, draggable warm-document tabs directly above the editor; shorten labels with language and ticket context while retaining full-path tooltips.
- Retain F7 suggestion editing, saving and undo behavior with the new workbench design, localisation and document permissions. Measure deleted/proposed text with the actual editor font and width so wrapped previews are not clipped; recalculate on layout and font changes without altering draft contents or remapping line numbers.
- Keep annotated-text context menus open on right-click, including suggestion view zones and injected deleted text in WebView2. Capture mouse-down before Monaco's cursor handling so the click that finishes a draft cannot reopen it on mouse-up.
- Reuse the retained caret row for the last struck line of an active multiline deletion ending before its final newline. Typing continues on that row instead of showing an extra empty row below the original; keep explicitly inserted newlines distinct. Normalize CRLF only in the DOM preview and preserve actual blank separators without changing document offsets or server text.
- Keep unfinished declarations ending at the colon or version number attributable to their localisation key during materialisation. Excluding partial-key deletions restores the Git line in place instead of preserving an orphan fragment and inserting another declaration; retain strict syntax diagnostics and the locale header's structural identity.
- Restore deleted groups at their Git position above untouched comment headings, including blank separators removed inside the group. Preserve per-key choices through any checkbox order and server confirmation; re-including the entire deletion removes its restored internal spacing again without changing the collaborative document.
- Restyle ticket creation/catalog, history, local-file controls, diagnostics and suggestion cards to match the workbench. Replace white native dropdown popups with themed keyboard-accessible lists; opening diff views no longer resets the selected editor theme.
- Name the existing wire protocol EaW Hub Sync Protocol (EHSP), with protocol version 21 remaining independent of the application version.
- Add English/Russian UI catalogs for Review, Desktop Agent, account management, updater progress, Windows alerts and deployment UI. Default to Russian only for Russian Windows UI languages; otherwise default to English. Persist manual language overrides locally.
- Resolve Review language before constructing tutorials and menus; use the selected language for dates and preserve localisation, discussion text, account names and paths verbatim.
- Add the additive `mod-contributor` role: edit English localisation and replacement files, read and discuss all documents, and manage own tickets. Require a translation role for suggestion decisions, ticket approval and application.
- Enforce document permissions on the server for CRDT, history restoration and conflict controls; guard local materialisation and batch replacement in Agent. Reconnect authenticated document sockets after role changes so stale privileges cannot survive.
- Allow senior translators to issue and manage mod-contributor invitations without permitting administrator role escalation.
- Fix the auto-pull startup deadlock when Review opens a server-confirmed outdated file before checkout updates. Preserve delivery/conflict/worktree guards and use the new Git checkout as the initial disk base so the old opening snapshot cannot be imported as an edit.
- Keep Review tabs in a stable opening order when switching or confirming document paths. Add drag-and-drop ordering with insertion markers and persist the chosen order without changing the active document or losing saved editor positions.
- Add an on-demand context-menu character count for a localisation line's quoted source value, including counts with and without whitespace. Keep dynamic references and formatting literal; no runtime expansion or HoI4 window-fit estimate is performed.
- Keep open Review documents subscribed across tab switches through one multiplexed local Agent connection. Isolate editor/CRDT/undo/discussion state per file and ticket; publish presence only for the active tab and include every warm document in repository-update safety checks.
- Sleep clean inactive tabs after five minutes by default, with configurable idle time and a soft limit of four warm editors. Protect drafts, local undo history, unconfirmed delivery, conflicts and materialisation; require Agent/server flush confirmation before releasing a document. Restore cursor/scroll on wake and reopen saved tabs lazily.
- Localise native Review errors and installer tasks/prompts. Prepare F8 metadata; no installer/deployer build or publication is included.

## 0.8.8F7

- Start Review document sync without waiting for the ticket catalog; reuse validated canonical snapshots and load branch change summaries in the background without relaxing access or Git conflict checks.
- Send only missing Agent-to-server Yjs state on connect while preserving offline deletion recovery and durable flush acknowledgements. Negotiate compact local variants to avoid duplicate shared and unchanged personal text; keep legacy clients supported.
- Add opt-in per-repository automatic fetch and fast-forward-only branch updates. Keep both off by default; provide manual check/update buttons and configurable intervals in Agent.
- Add an Update repository button to Review using the same guarded Agent service, explicit branch confirmation, live progress and actionable blocking reasons.
- Block Git updates on dirty/staged/untracked files, divergence, active Git operations, Review conflicts and unconfirmed edits. Drain materialisation, confirm server delivery, recheck branch/HEAD and reconnect Review using the new disk base.
- Show the blocking reason and new-commit count; optionally play one sound, flash the taskbar finitely and show a Windows notification per unresolved blocking episode. Network errors and ordinary synchronisation waits do not trigger these signals.
- Check for releases without downloading or installing automatically. Add an explicit «Update client» button with confirmation explaining the download, installation and restart.
- Show user-requested updates in a standalone progress window that remains visible while Agent is stopped. Display downloaded bytes and percentage, plus verification, installation and restart stages.
- Restart Agent after installation and verify the new version, process identity and Review discovery before reporting success; reopen Review if it was running. Keep update failures visible until dismissed.
- Prepare F7 metadata only; no installer or deployer has been built or published for this work-in-progress release.

## 0.8.8F6

- Fixed CRLF/LF mismatches in personal materialisation, initial/reloaded disk bases and deletion-placeholder restoration: own Windows saves no longer loop back as external merges, and checkbox toggles plus Ctrl+Z preserve the original Git spacing.
- Fixed disk materialisation after conflict resolution: the merge base advances only after the checked file is successfully written, and a new external edit cannot consume a stale server result.
- Bound canonical Git and disk conflict choices to snapshot IDs; outdated choices and partial resolutions cannot affect newer text.
- Preserved whole-file duplicate-count conflicts across Git updates and restarts; choosing Git or the personal side now applies that complete side.
- Normalised personal variants through unique/duplicate transitions and repaired legacy mixed occurrence IDs without creating phantom declarations.
- Rechecked offline disk changes after reconnect, removed deletion placeholders at file boundaries, and fixed a merge loop when inserting before the first key.
- Reduced large-file disk checks to UTF-8 byte patches with bounded gzip insertions and explicit size-limit errors instead of endless retries.
- Protocol 21 requires matching client and server updates.

## 0.8.8F5

- Removed the Notepad++ plugin, its native dependencies, named-pipe bridge, and DLL packaging. Review now launches independently; the client package and installer no longer require Notepad++.
- Review identifies each repeated localisation key by its occurrence number, so shared changes to duplicate declarations can be selected independently for the local Git working file.
- Client-side selections in duplicate-key files survive projection refreshes from an unchanged F4 server. Mismatched occurrence counts block only the affected key; a changed Git HEAD pauses materialisation instead of overwriting saved selections.
- Review's file picker keeps search results at a consistent row height even when only a few files match.
- Manual server backups use the dedicated backup token, refresh expired credentials, and show the underlying failure instead of only a process exit code.
- The updater's PowerShell source is UTF-8 with BOM, so Russian error/status text remains readable in the Agent window and Windows notifications; packaging checks enforce this encoding.
- Automatic updates now download the published Windows installer and its SHA-256 file, run the installer over the current client with administrator approval, and restart Agent and Review. Live GitHub release selection is covered by a published-asset check.

## 0.8.8F4

- The shared runtime package and Review UI are migrated to TypeScript. Security, Git, document-delivery and socket boundaries in Agent and Server use strict TypeScript contracts; the remaining large JavaScript coordinators are covered by `checkJs` to avoid a mechanical rewrite of stable code. The regular `typecheck` command runs both checks.
- Document synchronisation no longer accepts an acknowledgement without a pending flush, and the server rejects malformed JSON control messages before dispatching them to a room.
- Verified branch merges into `general-dev` transfer comment threads, retarget tickets while retaining their original comparison commit, and remove the old branch rooms only after the target comments are persisted. Missing files, unmerged personal/shared text, or legacy documents that cannot be identified stop the cleanup. Deleting a Git branch without a verified merge leaves its server data intact and pauses editing.
- Review has a read-only «Удалённые ветки» archive for saved server documents, comments and suggestions. Legacy rooms whose paths were not indexed can be opened by entering their known localisation path; opening the archive never creates a room or restores the Git branch.
- The approved `barrad` branch reads its canonical localisation and verifies ticket base commits from `MiszczTheMaste/equestria_dev`; all other branches continue using the official EaW repository.

## 0.8.8F3 – 2026-09-22

- Agent verifies the Git blob asynchronously before replacing a tracked file, so a save no longer blocks its event loop while retaining the freshness and disk-identity checks.
- Review batches card layout into one animation frame, measures card heights before applying positions and retains card nodes when only their text anchors move, avoiding repeated forced layouts and visual remounts.
- Author previews retain their cache across unchanged shared/Git bases, suppress duplicate requests and discard replies from an older base.
- Bulk localisation-key insertion uses linear-time anchor resolution instead of repeatedly scanning the growing document. Superseded personal projections no longer calculate an unused local-selection diff.
- Review keeps up to three completed Git comparisons as ready-to-display Monaco diff views. Switching back to one does not fetch, rewrite models, or recompute highlights; duplicate in-flight requests are suppressed. A new comparison still requires computation, now bounded to avoid multi-second CPU stalls, and remains behind a loading overlay until its highlights are ready. The closed editor keeps its geometry offscreen without automatic relayout, so repeated opens and closes do not trigger a costly render, and long lines wrap on both sides. A changed HEAD or file reloads the history from a pinned commit snapshot, while the Agent-side disk cache continues to serve text for other comparisons.

## 0.8.8F2 – 2026-09-21

- Large Review edits no longer allocate complete per-character copies merely to find one replacement. Suggestion provenance uses bounded typed-array history, and Monaco's exact edit ranges bypass the fallback whole-document comparison.
- Agent indexes UTF-8 positions once per document snapshot, skips unchanged one-second disk reads and duplicate merge-base writes, and retries a failed base write safely.
- Personal projections advance through revisioned byte patches. A response invalidated by newer typing becomes the base for the next request instead of being discarded, preventing continuous edits from starving local-file synchronisation.
- Server history is bounded in one serialization pass and releases decompressed old snapshots after persistence. Audit journal writes are coalesced, and per-client projection caches are bounded.
- Review snapshots are rebuilt only when their revision or anchored positions change; reservation snapshots receive the same deduplication. Personal-file patches sent to Review carry base and result hashes and recover with a full snapshot after any mismatch.
- Common edits confined to one localisation line bypass the full history parser while structural changes and duplicate keys retain the conservative parser path. Localisation-key index output is sorted so filesystem enumeration order cannot cause false changes.

## 0.8.8F1 – 2026-09-21

- Review caches UTF-8/UTF-16 position checkpoints, and Agent converts large-file cursor positions without per-character allocations. Presence and reservation-target snapshots update only the affected collaboration sections instead of rebuilding the complete panel for every participant message.
- Personal projections are coalesced during typing with a two-second maximum delay. Agent reuses an unchanged Git HEAD file and sends small personal-version edits after the first full snapshot instead of repeatedly transferring three complete texts; the closed local-file dialog is populated only when opened.
- Server history compression runs off the main event loop while preserving the captured revision and durable flush order. Agent polls Git asynchronously at a lower fallback rate.
- The localisation key-index worker reuses unchanged files and the Review endpoint answers unchanged index requests without retransmitting the full key list. Reading an unchanged personal projection no longer schedules a redundant server persistence write.

## 0.8.7F13 – 2026-09-21

- Review no longer draws yellow ambiguous-Unicode boxes around Cyrillic letters following Paradox colour codes. The change covers the main editor and diff views; invisible-character warnings remain enabled.

## 0.8.7F12 – 2026-09-19

- Review checks localisation syntax while editing, marking unclosed quotes, unknown escape sequences, missing value quotes, duplicate keys and malformed `$...$`, `§...`, `£...` and `[...]` markup directly in Monaco. A Problems list navigates to each issue and the first duplicate. Checking stays local in a worker; unchanged markers remain visible while new results are calculated.
- The linter requires a language header matching the opened file and tokenises references, variable expressions, dynamic loc and both valid icon forms independently, so one broken token no longer hides a neighbouring error. Common HOI4 formatter and array/scope forms are covered without treating colour switches or an empty `$VALUE|$` formatter as errors.
- Desktop Agent supplies a read-only index of localisation keys from the local repository. Review uses it for conservative unresolved `$KEY$` hints, including keys in other files; the file text is not sent to a remote validator. Runtime and vanilla references without a matching local namespace are intentionally not flagged.

## 0.8.7F11 – 2026-09-19

- Review autosave checks the exact disk base before replacing a file, so a concurrent external edit is reconciled instead of erased.
- Closing the last document waits for server persistence; edits not confirmed as delivered remain in a local Yjs recovery update for the next connection.
- Personal projections no longer remain uninitialised when edits arrive during every request. External merge completion now forwards its notice correctly.
- Protocol 19 adds an explicit durable document flush acknowledgement and requires the server and Desktop Agent to be upgraded together.

## 0.8.7F10 – 2026-09-14

- The server builds its large supplemental Russian dictionary in an isolated worker, so a cold dictionary request can no longer block authentication or collaborative document WebSockets.
- Review waits for `documentReady` before loading spellchecking assets, keeping document startup ahead of optional editor assistance.
- Spelling markers remain visible while an updated viewport result is being calculated, eliminating flashes during typing and scrolling. Hovering a marked word opens nothing; its right-click menu offers direct shared-dictionary insertion and the explicit quick-fix panel.

## 0.8.7F9 – 2026-09-13

- Versionless Paradox localisation keys now work consistently in batch replacement, English-original lookup, scroll synchronisation, editor highlighting and Git ticket summaries. Regression tests cover both `key:0 "value"` and `key: "value"` forms.
- Reservation updates use keyed atomic snapshots, preserving existing UI nodes and scroll position instead of flashing on every document edit. The reservation list expands to the window boundary before scrolling.
- Review cards are anchored beside their source text with collision handling and connecting guides. Editor settings add dark, light and high-contrast themes plus font family, size and line-height controls.
- Russian spellchecking runs locally in a background worker over only the visible text. The server distributes the LibreOffice dictionary plus a compact index of over two million additional Russian word forms and surnames, and every authenticated participant can extend one shared team dictionary. Files and fragments are never sent for checking, and replacements remain explicit user actions.
- Persistent file tabs, repository localisation search, cursor/scroll restoration and a unified Review launcher reduce repeated navigation. The launcher starts Agent when needed and restores the most recently reviewed document.

## 0.8.7F8 – 2026-09-12

- Git refreshes and history restores preserve comment and suggestion locations using bounded key-and-context fallback anchors. Unrecoverable discussions are reported as orphaned instead of silently moving to the beginning of the file.
- Ticket apply and rebase operations lock every participating room and recheck revisions immediately before replacement. Rebase verifies the requested Git commit before changing ticket documents, and queued CRDT updates repeat their write-authorisation check before application.
- Deleted ticket rooms cannot be recreated by an already queued persistence write. Late disk reads from detached Review bindings are ignored, and localisation audit cache keys and results are now computed from the same immutable pair of file snapshots.

## 0.8.7F7 – 2026-09-11

- Desktop Agent now keeps a bounded, compressed local cache for immutable Hub history versions, Git history comparisons, ticket file diffs, and localisation audits. Cache keys include the source revision or content fingerprint, so changed inputs cannot reuse stale comparisons.
- Review settings show the cache entry count and disk usage and can clear the cache immediately. Cached data remains local, contains no credentials, is capped at 256 MiB and can always be recreated from its original sources.

## 0.8.7F6 – 2026-09-10

- Per-key local-file glyphs are anchored to the first visual row of each real Monaco model line, so wrapping a long localisation value no longer repeats the checkbox on every display row.
- Personal-variant conflicts are returned only to authors who participate in them. Unrelated users no longer see other contributors' collisions presented as conflicts with their own working file.
- Batch key replacement escapes only ASCII double quotes used by Paradox localisation syntax; Russian guillemets such as `«текст»` are preserved verbatim.
- Git refreshes and history restores re-anchor every reservation to its saved localisation keys after replacing the CRDT text. Existing collapsed reservations are repaired when their room is loaded; reservations whose keys were actually removed are reported as orphaned instead of as empty ranges at the start of the file.
- Accepted-suggestion history now records and displays the proposal creator separately from the person who accepted it. Personal-file ownership follows the accepter; legacy entries are reconciled with retained suggestion decisions where possible and no longer attribute accepted shared text to the proposal creator.

## 0.8.7F5 – 2026-09-10

- Review now exposes one local-file checkbox per localisation key that differs from Git HEAD. Each shared modification, addition, or deletion can be included or returned to Git independently; the dialog shows exact before/after lines, gutter markers allow direct toggling, and a persistent banner warns whenever selected shared changes are present in the working file.
- The Notepad++ plugin now exposes only `Open current file in Review`; its editor synchronisation, panel, overlays and collaboration commands are permanently disabled with no configuration switch. The corresponding mandatory training segment was raised to revision 2 so existing users see the change.
- Canonical Git refresh now recognises both `key:0 "Value"` and `key: "Value"` localisation entries, so versionless keys produce precise per-key merges and conflicts instead of blocking the whole shared document as a structure conflict.
- Opening a persisted room now refreshes canonical Git before the initial client sync and includes any pending per-key conflicts immediately, instead of showing a stale file-outdated block with an empty conflict list until the periodic refresh.
- Content-changing Review actions automatically select the "Git + my changes" working-file mode, so their personal projection is materialised without another manual choice.
- Discarding a complete working-file change back to Git HEAD, including immediately after a Review save, now resets only that user's local projection; the shared document and other contributors remain untouched.

## 0.8.7F4 – 2026-09-09

- Opening an existing file no longer folds other contributors' shared edits into the local user's personal Git file. Disk reconciliation now keeps separate shared and personal merge results, including for external file edits and conflict resolution.
- Reservations now recognise localisation entries written both as `key:0 "Value"` and as `key: "Value"`, while continuing to ignore language headers and blank values.
- Review waits for the initial personal merge base before initialising any document, preventing startup edits from racing personal materialisation.
- Deleting a ticket closes its catalog view immediately, so rendering a large, soon-to-be-removed document list no longer stalls the interface.
- WebSocket document messages are processed in arrival order, and graceful shutdown waits for queued messages before flushing rooms.
- Integration suites run serially to avoid shared-server and persistence races in CI.
- Protocol 18 requires updating the server and Desktop Agent together.

## 0.8.7F3 – 2026-09-07

- Mandatory training opens only after a full authenticated server response has explicitly returned the account's progress and confirmed that a current segment is incomplete. Initial Agent greetings and compact WebSocket room identities no longer treat missing progress as an empty account.
- Open Review windows recover after Agent restarts. Activation is preserved even when cursor anchors refer to a document that the new Agent has not synchronised yet.
- Ticket catalog changes reach other connected users immediately. Revision checks, catalog opening and reconnects recover missed changes while preserving unsaved metadata fields.
- Added independent, durable server audit records for ticket operations, discussions, suggestions, reservations, document edits and account management. Deletions record the attempt before mutation and the final result afterwards.
- Audit records use authenticated account identities, survive object deletion, and are included in server backups. EaW Hub Admin provides filtering and pagination; Team Management has no audit UI or endpoint, and senior translators cannot read audit records. No deleted-object restoration was added.
- Daily backup scheduling converts the selected time to the DateTime required by Windows Task Scheduler. The schedule runs at local 03:00 under the logged-in user and catches up when available.
- Replaced browser confirmation boxes in Review with compact confirmations beside the triggering action, including keyboard cancellation and protection against stale targets.
- Windows CI now compares canonical paths safely when simulating atomic replacement failures, and an invalidated in-flight personal-file write is scheduled again instead of being lost.

## 0.8.7F2 – 2026-09-06

- Review now exchanges Yjs updates directly with Agent. In-flight typing, multi-cursor edits, reconnect replay and anchored selections no longer depend on stale byte offsets or debounced text snapshots.
- Personal variants retain their Git base and rebase onto new HEAD versions. Incorporated edits are retired; unresolved personal Git conflicts stop file writes and offer an explicit choice in Review.
- History schema 4 persists the rebase base and pending conflicts. Older variants without provable Git ancestry remain available for inspection and require confirmation before materialisation.
- Personal projection requests recover after disconnects and timeouts, ignore stale replies, and preserve valid empty documents without falling back to another user's shared text.
- Personal variants and three-way merges preserve blank-line positions, comment anchors, key order and final-line structure.
- Ticket editing events are immutable and have distinct cursors, so ten-minute notification digests receive every increment.
- Local files are written to a synced sibling temporary file and atomically replaced, with identity, Git freshness and save-generation checks before replacement. Failures leave the original intact.
- Protocol 16 requires updating both the server and Desktop Agent. Review and Agent are distributed together; legacy snapshot IPC remains available to the opt-in Notepad++ integration.

## 0.8.7F1 – 2026-09-05

- Added modular server-synchronised onboarding and local notification preferences.
- Added immediate discussion notifications plus separate ten-minute digests for suggestion decisions, ticket state, and ticket editing statistics.
- Added Russian/English key auditing, language-scoped batch replacement, and safe inner-quote escaping.
- Review now reports newer releases, wraps every diff, focuses English originals, preserves conflict scrolling, and supports fullscreen Git diff views.
- Closing Agent exits by default; notification-area operation is now an explicit option.
- Git history diff now wraps both panes, while key/line comparison is an aligned Russian/English semantic diff with missing and duplicate keys.
- The tutorial now uses the available Review window and keeps completed segments stable across branch and ticket switches.
- Removed the experimental translator and renamed «Помощь» to «Настройки».
- Localisation audit now has a strict physical-line mode that highlights every misplaced blank line, out-of-order key and standalone comment; inline comment tails remain visible without affecting the diff.
- Batch key replacement now consumes complete legacy values containing unescaped inner quotes instead of leaving duplicated text behind.

## 0.8.6F4 – 2026-09-01

- Added branch-aware collaborative documents for Russian, English and replacement localisation files.
- Isolated each user's working file from changes made by other participants while retaining a shared review document.
- Added Git freshness checks, per-file editing blocks, hot branch switching and conflict inspection.
- Added Git history diff selection between arbitrary commits.
- Added account suspension, invitation management and senior translator administration.
- Added opt-in Notepad++ integration, safer review startup and local reconciliation controls.
- Added a Windows deployment utility and server backup/restore tooling.
- Fixed synchronization races, stale visual conflicts, review navigation and incremental-edit rendering issues.

This is an early beta and the program is still rough. Back up project and server data before upgrades.
- Render U+2014 em dashes longer in Review and comparisons using an original single-glyph display font. U+2013 en dashes, copied text and saved localisation bytes are unchanged.
- Add an opt-in experimental text-language mode to key replacement while keeping Classic as the default. Ignore comments and filter values dominated by the other script before checking input duplicates. Exclude technical insertions from Cyrillic/Latin counts, retain neutral values and duplicate errors, recognise English-original/Russian-translation review headings, and show skipped keys with their reasons. Recompute the same filter on apply and invalidate stale previews after changing input, language or mode.
- Raise only key-replacement preview/apply JSON request limits to 1 MiB, including source text and file metadata. Keep the 500 selected-key limit and other endpoint budgets unchanged; explain the limit in Review and localise oversize errors.
- Reject ambiguous value/comment quote boundaries in experimental key replacement instead of silently truncating text at an internal quote before #. Preserve Classic parsing and existing empty-value/duplicate rules. Show skipped and empty value counts in experimental apply confirmation; translate parser errors in Review.
- Respect escaped quotes when reading existing replacement values, so a later replacement removes the complete previous value rather than leaving a tail after #.
- Block key replacement in both modes when a selected repository value has ambiguous quote/comment boundaries. Report its file, key and source line, refuse the entire batch before writing, and protect direct low-level replacements. Unselected ambiguous keys remain untouched and do not block unrelated replacements.
