# CLAUDE.md

See root CLAUDE.md for common module development patterns.

## Overview

Modular Agent Desktop is a Tauri 2 desktop application that composes modules into an agent. It provides a visual editor for creating and managing patches.

## Build & Development Commands

```bash
# Full Tauri app development
npm run tauri dev

# Build Rust backend (from anywhere in the workspace)
cargo build -p modular-agent-desktop

# Custom build (select module packages to include)
cargo run --manifest-path ../../tools/ma-config/Cargo.toml -- desktop

# Type checking
npm run check

# Format code
npm run format

# Run tests
npm test
```

## Tech Stack

- **Frontend**: Svelte 5 + SvelteKit (static adapter), TypeScript, Tailwind CSS
- **Backend**: Rust with Tauri 2
- **Core**: `modular-agent-core` crate provides the module runtime

## Directory Structure

```
src/                    # Svelte frontend
  routes/               # SvelteKit pages
    patch_editor/      # Visual module workflow editor (thin page shell)
    open_patches/       # The patches core has loaded: list, run switch, Run on Start
    logs/               # Log viewer (production debug)
  lib/
    module.ts            # Tauri command wrappers, patch conversion utilities, setCoreSettings (partial merge + store update)
    frames.ts           # Pure helpers for frames on the canvas: frame nodes, canvas ↔ frame-relative positions, which frame a point is in
    core-settings-store.svelte.ts # Reactive CoreSettings singleton ($state fields, $derived hotkeys), CORE_DEFAULTS constant — consumed by EditorState, editor-canvas, +layout, the settings sections
    hotkeys.ts          # Keyboard shortcut definitions, matching, resolving, formatting
    layered-settings.ts # SettingsSource / LayeredValue types and helpers for settings read from several settings.json (see "Settings Dialog")
    loaded-patches-store.svelte.ts # The patches core has loaded, re-read on patch events (see "State Owned by the Backend")
    log-store.svelte.ts # Global log store + console capture (ma:log listener, monkey-patch)
    sanitize.ts         # HTML sanitization utilities (sanitizeHtml, renderMarkdown, escapeHtml, isSafeImageSrc)
    shared.svelte.ts    # Global module event bus ($state + seq counter, replaces old writable stores)
    tab-store.svelte.ts # Multi-tab state singleton (tabs, activeTabId)
    modular_agent.ts    # Low-level Tauri invoke wrappers
    types.ts            # TypeScript type definitions
    components/
      patch-editor/    # Patch editor components (context-based, multi-instance)
        editor-host.svelte    # Tab instance container (renders all tabs, visibility toggle)
        editor-instance.svelte # Per-tab wrapper (SvelteFlowProvider scope, EditorState creation)
        context.svelte.ts  # EditorState class + setEditor/useEditor context API
        history.svelte.ts  # Command pattern undo/redo (CommandHistory + 15 command classes)
        editor-canvas.svelte  # SvelteFlow canvas, keyboard shortcuts, module list popup
        editor-header.svelte  # Header bar (menubar, patch name, play/stop, status)
        module-node.svelte     # Module node component with event subscriptions
        frame-node.svelte     # Frame node: rectangle, header (name, key, instance select), resize
        instances.ts          # Pure helpers for the instance view (keys, node carry-over, per-frame composition)
        module-config.svelte   # Module config input/display (node view, with Handles)
        sidebar-config.svelte # Module config input (sidebar, input renderers only, no readonly/hidden)
        node-base.svelte      # Base node frame with handles
        node-context-menu.svelte  # Right-click context menu
        menubar.svelte        # File menu (New/Save/Import/Export)
        patch-name.svelte    # Breadcrumb path display
        messages.svelte       # Message display
      settings/           # Settings dialog (see "Settings Dialog")
      run-switch.svelte   # Run toggle (titlebar + patch list)
      module-list/       # Module category tree (popup, click to add)
      ui/               # shadcn-svelte UI components
        sonner/           # Toaster with OS-specific offset (Windows custom titlebar)

src-tauri/src/          # Rust backend
  lib.rs                # Tauri app setup and command registration
  modular_agent_desktop/
    app.rs              # ModularAgentApp state, patch management, choosing and switching the workspace
    settings.rs         # CoreSettings (UI / app settings), workspace settings (layered global configs, MCP server)
    observer.rs         # ModularAgentEvent → Tauri event bridge
    tray.rs             # System tray
    window.rs           # Window management
    autostart.rs        # OS login entry, bound to one workspace
    instance.rs         # One running app per user config directory
    launch_state.rs     # state.json: recent workspaces, autostart workspace
    logging.rs          # tracing subscriber: stdout, log file, log viewer; log_cmd for the console
    picker.rs           # Folder dialog (in a child process) when no workspace is known
    shortcut.rs         # Global keyboard shortcuts
```

## Key Concepts

- **Workspace**: the directory given as `--workspace <dir>`, otherwise the one opened last, opened with core's `Workspace` (feature `workspace`) — the same directory `ma serve --workspace <dir>` runs. Its `.modular_agent/` holds `settings.json` (`auto_start_patches`, the module global configs `modules`, and `mcp_server`) and `patches/` (the patch JSON files); when the workspace is the home directory that is `~/.modular_agent/`, the user's config directory. `app::init_workspace_dir` decides it in `run()`, after the instance claim and before the Tauri builder: `choose_workspace` takes `--workspace` (made absolute against the launch directory; a directory that does not exist is an error printed to stderr, never created), then the first of `recent_workspaces` in the launch state if that directory still exists, and otherwise has the user asked (see **Asking for a workspace**) — never the home directory by default, because opening a workspace starts its auto-start patches. It then records it as the last one opened and stores it with the parsed `--settings` in a `OnceLock` that `workspace_dir()` and `launch_settings()` return — every path into the workspace goes through `workspace_dir()` (`patches_dir()` is `<workspace>/.modular_agent/patches`). `settings::init_workspace` then makes it the process working directory (relative paths in patches resolve against it, as under `ma`), opens it with `user_config_dir()` and the `--settings` overrides, and gives core a `DirSavedStore` on `.modular_agent/saved/` for the modules' saved values; an unreadable `settings.json` stops startup rather than being reset, since the next save would overwrite it. Unless the workspace is the home directory, the window title and tray tooltip show it. The Tauri store (`CoreSettings`), window state and log file are not per workspace.
- **Launch state** (`launch_state.rs`): `state.json` in the user's config directory (`user_config_dir()`, so `MA_CONFIG_DIR` moves it) holds `recent_workspaces` (most recent first, 10 at most; the first is what a launch without `--workspace` opens) and `autostart_workspace`. It is read with plain file I/O because the workspace is decided before the Tauri app exists, and it is state rather than a setting, so it is not in `settings.json`. An unreadable file counts as empty.
- **Asking for a workspace** (`picker.rs`): with no `--workspace` and no usable last workspace (first launch, or the directory is gone), `picker::ask` starts this same executable with `--pick-workspace [missing dir]`. That process is a Tauri app with its windows removed from the config; it shows a folder dialog starting in the home directory, prints `workspace=<dir>` on stdout and exits. A cancelled dialog ends the launch without opening anything. It is a separate process because a native dialog needs a running event loop, while the workspace must be known before the app's own loop starts; `run()` therefore expands `generate_context!()` once and hands it to whichever of the two it becomes.
- **Switching workspaces**: the title bar's workspace menu (`titlebar.svelte`: Open Workspace…, Home, the recent ones from `get_workspace_cmd`) calls `switch_workspace_cmd`, after a confirmation when a tab has unsaved changes. One process serves one workspace (working directory, global configs, MCP server), so a switch is a restart: the command stores the target and calls `app.exit(0)`, and `app::reopen_on_switch`, the last step of `RunEvent::Exit`, gives up the instance claim (`instance::release`) and starts the executable with `--workspace <dir>`. Releasing first matters — the new process would otherwise take this one for the running app and exit. `--settings` is not carried over. Under `tauri dev` the dev server stops with the first process.
- **Settings sources**: `settings.json` is layered, lowest precedence first — the user's (`~/.modular_agent/settings.json`; `MA_CONFIG_DIR` moves the directory), the workspace's (`<workspace>/.modular_agent/settings.json`), and the command line's (`--settings <file-or-json>`: a JSON object or the path of a file holding one, never written to a file). In the home directory the first two are one file, so there is one file source, labeled "user". `modules` is overridden per module and key, `mcp_server` field by field; `auto_start_patches` is the workspace's own.
- **One app at a time** (`instance.rs`): one workspace is open at a time. `instance::acquire` runs first in `run()`, before the workspace is decided, and claims the user's config directory — a named pipe on Windows, a Unix socket elsewhere, named after a hash of the directory's canonical path (`instance_key` creates the directory first, so the first launch and later ones agree). If another process holds it, the launch connects (which makes that app call `window::show_main`) and exits without creating a window or asking anything, whatever `--workspace` it was given. The key is the config directory rather than a constant so that an app started with another `MA_CONFIG_DIR` runs alongside the everyday one, with its own launch state. This replaces tauri-plugin-single-instance, whose key is the app identifier on Windows and macOS. On Windows the second launch calls `AllowSetForegroundWindow` first, or the first app could not raise its window.
- **Autostart** (`autostart.rs`): starting at login is the OS's login entry, not a stored setting. The plugin is built with `--workspace=<dir>` as its argument (`workspace_arg` spells it per OS: quoted for the registry `Run` command line and for an XDG `Exec` line, XML-escaped for a LaunchAgent plist), so login opens the workspace autostart was turned on in rather than the last one. There is one entry: turning it on in another workspace moves it there. `autostart_workspace` in the launch state records the directory, since the entry's arguments cannot be read back; `get_autostart_cmd` reports enabled only when the entry exists and names this workspace, and otherwise the other workspace it opens. An entry found without `autostart_workspace` (written before workspaces could change) is rewritten for the current workspace at startup. When the directory is missing at login the launch fails like any `--workspace` naming a missing directory, and the entry and `autostart_workspace` are kept: the directory may be on a drive that is not there yet.
- **ModularAgent**: Core runtime from `modular-agent-core` that manages module lifecycle
- **ModularAgentApp**: Tauri state wrapper managing patches and the ModularAgent instance
- **tauri-plugin-modular-agent**: Plugin providing `ModularAgentExt` trait for accessing ModularAgent from Tauri. Its JS bindings (`tauri-plugin-modular-agent-api`) are aliased in `svelte.config.js` to the crate's `guest-js/index.ts` source, so the gitignored `dist-js/` is never built for the app (it matters only for npm publish); `@tauri-apps/api` imports from there resolve to the desktop's copy (`resolve.dedupe` in `vite.config.js`, `kit.typescript.config` paths for svelte-check).

## Patch Editor Architecture

The patch editor keeps per-tab instances alive using CSS visibility toggling. Tab switching is instant — no component destruction/recreation.

- **`EditorHost`** (`editor-host.svelte`): Renders all open tabs simultaneously via `{#each tabStore.tabs}`. Active tab gets `visibility: visible`, others get `visibility: hidden` (not `display: none` — SvelteFlow needs layout dimensions). Loads patch data from backend on tab open, cleans up on tab close. Uses `untrack()` to avoid `$effect` infinite loops when managing the `flows` record.
- **`EditorInstance`** (`editor-instance.svelte`): Per-tab wrapper inside `SvelteFlowProvider`. Creates `EditorState` via `setEditor()`, syncs `active` prop, and dispatches `resize` event when becoming visible.
- **`EditorState`** class (`context.svelte.ts`): Holds all editor state (`nodes`, `edges`, `running`, etc.) and methods (save, start/stop, clipboard, node operations). Created via `setEditor()`, consumed via `useEditor()`. Has `active` property — titlebar bindings and `$effect.pre` for title sync are gated with `if (!this.active) return;`.
- **`shared.svelte.ts`**: Global module event bus using `$state` + monotonic `seq` counter. `SharedModuleEvents` class keyed by module ID. Tauri listeners update entries regardless of tab visibility — non-active tabs continue receiving backend events (nodes stay mounted).
- **`tab-store.svelte.ts`**: Global tab state singleton. Navigation entry points (`nav-patches`, `editor-canvas`, `context.svelte.ts`) call `tabStore.openTab()` before `goto()`. The `[id]/+page.svelte` route only handles deep-link tab activation — its `$effect` uses `untrack()` to avoid reacting to `tabStore.tabs` changes (only reacts to route param changes). Without this, `closeTab` modifying `tabs` would re-trigger the deep-link handler before navigation completes.
- **Tab close lifecycle**: `closeTab()` removes tab from `tabStore.tabs` → `editor-host` `$effect` removes `flows` entry and calls `closePatch(id)` (fire-and-forget, only for stopped patches) → backend `close_patch` calls `remove_patch` (idempotent) and removes name→ID mapping. If `loadFlow` was still in progress when tab closed, the `finally` block handles backend cleanup.
- **Window event handlers**: All `<svelte:window>` handlers in `editor-canvas.svelte` are guarded with `if (!editor.active) return;` to prevent multiple instances from handling the same event.
- **DOM scoping**: `document.querySelector('.svelte-flow')` is replaced with `bind:this` + scoped `canvasContainer.querySelector()` since multiple SvelteFlow instances coexist in the DOM.
- **Config components**: `module-config.svelte` (node view, has display + input renderers and Handles) and `sidebar-config.svelte` (sidebar, input renderers only — skips readonly/hidden configs). Adding a new input renderer type requires updating both. Numbers and JSON go through `parseConfigInput` (`lib/config-input.ts`), which only validates — whether to send stays with each handler: Enter always sends, even an unchanged value (a running Integer Input re-emits on it), while blur sends a number only when it changed. Object and array configs parse as `"json"` (any JSON value: Object Input and others read them that way). Rejected JSON is kept in `draft`, shown instead of the config value until corrected or cancelled; the `{#each}` over configs is keyed (by node in the inspector) so a draft stays with its config. Escape cancels an edit that has not been sent yet in every text field (`cancelEdit`): it puts the config value back and keeps focus. `edited` (typed in since focus or since the cancel) decides both whether Escape has anything to cancel — otherwise it passes through to the canvas — and whether `change` sends, so the blur after a cancel sends nothing. During IME composition Escape is left to the IME, here and in `editor-canvas.svelte`'s Escape handling.
- **Resize snap**: `node-base.svelte` uses `$state` (not `$derived`) for `wd`/`ht` so that custom absolute-grid snapping in `onResize` isn't clobbered by SvelteFlow's `onChange` writing unsnapped values to the store. `localResizing` plain flag guards the `$effect` that syncs props → `wd`/`ht`. `editor.resizing` disables `effectiveSnapGrid` during resize so SvelteFlow's built-in delta snap doesn't interfere. Definitions with `hints.free_size` opt out: their resize skips the snapping and the 1-grid minimum entirely, and `editor.draggingFreeSize` (set in `handleNodeDragStart` when every dragged node is free_size) disables `effectiveSnapGrid` during drag so their position doesn't snap either. `hints.no_resize` hides the `NodeResizer` handles entirely. Frames are not tied to the grid either: dragging one counts like a free_size node, `frame-node.svelte` sets `editor.resizing` while it is resized, and a new one is placed where the pointer is.
- **Initial node size**: `AddModuleCommand.execute()` uses `ModuleDefinition.hints.width/height` (grid unit multipliers) when available, falling back to 1 grid unit (`snapGridSize`). Pre-existing `spec.width/height` from `newModuleSpec()` takes priority over hints. With `hints.free_size`, `width`/`height` are pixel values instead of grid multipliers (fallback 120px).
- **Node title color**: `module-node.svelte` uses `resolveNodeColor(data, moduleDef)` from `module.ts` — `data.color` (per-instance) > `moduleDef.hints.color` (per-definition) > kind-based fallback. Supports both palette indices (1-7) and hex codes (`#rrggbb`). Changeable via inspector (single node, hex supported) or context menu Color submenu (multi-node batch, palette only). `KIND_COLOR_DEFAULTS` in `module.ts` is the shared kind→palette-index mapping used by both inspector and context menu "Apply to ports".
- **Node background color**: `bg_color` extension > `moduleDef.hints.bg_color`, no fallback (null = default gray). When set, both body and title bar are opaque by default; a UI package can override the body via a `nodeStyles` entry keyed on def_name (e.g. Note gets an 85% translucent body). Disabled (`bg-muted`) and unknown-definition (`bg-destructive`) styling takes precedence.
- **Node foreground color**: `fg_color` extension > `moduleDef.hints.fg_color`, no fallback (null = theme default). Applied as `style:color` on the node body in `node-base.svelte`, so body text (incl. markdown) inherits it; the title bar text stays governed by `color`, and port labels keep their own colors. Same disabled/unknown-definition suppression as `bg_color`. Note ships `fg_color="#44403b"` so its sticky body stays readable in dark theme.
- **Port colors**: `port_colors` extension (`Record<string, number | string>`) overrides per-port handle/label colors and edge stroke colors from that port. Inspector provides "Apply to ports" (copies title color to all non-err ports) and "Clear". Edge creation in all 5 code paths (`patchToFlow`, `handleBeforeConnect`, `AddConnectionCommand.execute`, `DeleteCommand.undo`, `PasteCommand.execute`) passes `sourcePortColors` to `connectionSpecToEdge`. `refreshEdgeColorsForNode()` on `EditorState` updates existing edges when `port_colors` changes (including undo/redo).
- **Per-instance extensions**: `EXTENSION_KEYS` registry in `inspector-state.svelte.ts` lists extension keys (currently `["color", "port_colors", "bg_color", "fg_color"]`); adding a new extension = add key + add UI in `inspector.svelte` + add rendering where the node is drawn (`module-node.svelte` or `node-base.svelte`). Inspector sync uses `_lastSyncedData` reference comparison to detect `updateNodeData` changes on the same selected node (enables undo/redo sync without ad-hoc patches).
- **Extension persistence**: `ModuleSpec.extensions` (`#[serde(flatten)]`) stores extension values; `updateModuleSpec` with `null` removes the key (Rust `spec.rs` `update()` calls `shift_remove` on null). Frontend sends `undefined` to `updateNodeData` and `null` to `updateModuleSpec` when clearing.
- **Connection opacity**: Applied via CSS custom property `--connection-opacity` on the canvas container div, consumed by `stroke-opacity` on `.svelte-flow__edge-path` and `.svelte-flow__connection-path`. Selected edges always render at full opacity. Default 80%, configurable in Core Settings (`connection_opacity: 0.0–1.0`).
- **Frames** (core `spec.rs`: `PatchSpec::frames`, `ModuleSpec::frame`): a frame is a node of type `frame` (`frame-node.svelte`, id `frame:<frame id>` so that it cannot collide with a module's runtime id), and a module in it is a child node (`parentId`). `nodes` is `CanvasNode[]` (`PatchNode | FrameNode`); code that is about modules narrows with `isFrameNode`.
  - **Coordinates**: specs, the backend and the undo commands use canvas positions; only `node.position` of a child is relative to its frame. `frames.ts` converts (`canvasPosition`, `positionInFrame`, `placeNode`), and `EditorState.moveNodeTo(id, canvasPosition, frame?)` is the one place that moves a node, changes its frame and stores both.
  - **Order**: SvelteFlow needs a parent ahead of its children in the array, so frames always come first (`framesFirst`; `patchToFlow`, `reconcileFlow` and `AddFrameCommand` keep it). Frames have `zIndex` -3000, below the `background` hint's nodes.
  - **Membership**: a module is in the frame the middle of its node is on (`frameAt`; never for a `shared` type). It is decided when a module is dropped, added or pasted, and when a frame is added, dropped or resized (`frameChanges`: a module in no frame that the rectangle now covers goes in, one of the frame's that it no longer covers goes out), so that what is drawn in a frame is what is in it. A pasted module does not keep the frame it was copied from.
  - **Pointer**: the node wrapper of a frame has `pointer-events: none` — its area belongs to the pane (double-click add, pane menu, panning, box selection). Only the header (the drag handle, `dragHandle`) and the resize controls take the pointer. The name is text until it is double-clicked, so that the header can be dragged anywhere but on the key field and the instance select.
  - **Menu**: a right-click on a frame's header or area opens the pane's menu, which then has "Copy frame id" and "Delete frame" (`paneContextMenuFrame`). The id is the `frame_id` that `Saved Instances` and the MCP `clear_saved` take, and the menu is the only place the window gives it. Deleting a frame, there or with the delete key, keeps its modules, in no frame.
  - **Delete key**: `onbeforedelete` on `<SvelteFlow>` refuses every delete of SvelteFlow's own — the editor's handler in `handleKeydown` is the only one, because SvelteFlow's would remove a frame's children with it. Not `deleteKey={null}`: SvelteFlow's key handler then logs a `svelte-put/shortcut` warning on every key event.
- **Instances** (core `instance.rs`): the frames of a running patch can have instances, and each frame shows either the modules of the patch's spec — the primary instance — or one of its instances. `EditorState` fetches `instances` (`getPatchInstances`: each with its frame and id) on every `ma:patch_structure_changed` — from any origin, through `sharedPatchEvents.structureRevision`, since a structure change makes instances stale whoever made it — and on `ma:patch_instances_changed`.
  - **Switching**: the select in a frame's header (shown while the frame has instances) calls `selectInstance(frameId, id | null)`; `shownInstances` is the table frame id → `InstanceId`, and the other frames go on showing what they show. The canvas is `composeFlow(patch, shown)` (`instances.ts`): the flow of the patch's spec with, for each frame in the table, the copies from `getInstanceSpec` in place of the frame's modules — under their own module ids, so the module events, statuses and `getModuleSpec` work on them unchanged — and the connections of that instance wherever one touches a copy. The primary instance's flow is set aside in `primaryFlow` while any frame shows an instance. A node that stays on the canvas keeps its object (`keepShown`), so what it displays carries over in both directions (`restoreNodes`). A value a module only emits for display is not in any spec: a copy shows it from the next update on.
  - **Read-only**: while any frame shows an instance the whole canvas is read-only (`editor.readonly`, a badge at the top left), stale or not, because an edit changes the patch, which is what the primary instance runs. The canvas turns off dragging, connecting and selecting; `EditorState` returns early from the edits that need no selection (add, paste, undo/redo, config, title, extension, resize, the frame edits, the context menus and the module list); `module-config.svelte` renders values with its display renderers. `updateNodeConfig` is also what stops a control on a copy (a button, an input) from sending into an instance. External merges are skipped meanwhile and run when every frame shows the primary instance again. A released instance (stopping the patch releases all) puts its frame back to the primary one.
  - **Ports**: a port's handle is a hollow circle, a 2px border in the port's color; a `config:` handle is a filled one.
- **Port lights**: a value passing a port lights the inside of its handle in `--module-highlight`, fading out; connections and nodes do not light up. `shared.svelte.ts` keeps, per module, the seq of the last value each port took (`portIn`, from `ma:module_in`; a `config:` port included) and sent (`portOut`, from `ma:module_out`, emitted when the module sends, before delivery — so an output lights whether or not it is connected, and ahead of the input when the connection is full). `port-light.svelte` is a child of the `Handle` and covers the area inside its border; `node-base.svelte` puts one in every port handle and `module-config.svelte` in the `config:` handle.
- **Keyboard shortcuts**: See "Keyboard Shortcuts" section below.
- **Undo/Redo**: See "Undo/Redo (Command Pattern)" section below.

## Keyboard Shortcuts

All keyboard shortcuts are defined in `src/lib/hotkeys.ts` and customizable via Settings → Shortcuts.

- **`hotkeys.ts`**: Central module — `DEFAULT_HOTKEYS` definitions, `matchHotkey()` matcher, `resolveHotkeys()` / `resolveQuickAddModules()` resolvers, `formatHotkey()` display formatter.
- **`editor-canvas.svelte`**: Table-driven `handleKeydown` dispatches via action table + `matchHotkey()`. Hardcoded: Escape (popup close), Alt (snap modifier), Ctrl+R (block refresh).
- **`+layout.svelte`**: Fullscreen toggle via `matchHotkey()` + `event.preventDefault()`. Editor-canvas checks `event.defaultPrevented` to avoid double-handling.
- **Context menus**: `pane-context-menu.svelte` and `node-context-menu.svelte` display shortcuts dynamically via `formatHotkey()` + `hotkeys` prop.
- **Settings storage**: `shortcut_keys` in `CoreSettings` (Rust `HashMap<String, String>`). Quick Add module assignments use `quick_add.N.module` keys in the same map.
- **Key format**: `mod+s` (mod = Cmd on macOS, Ctrl on Win/Linux), `shift+a`, `f11`. Sequences: `"a 1"` (space-separated chords, 500ms timeout).
- **Quick Add**: `mod+1`–`mod+5` place modules at mouse position. Both key binding and module type are user-customizable.

## Settings Dialog

Settings is a modal dialog (`components/settings/settings-dialog.svelte`), mounted once in `+layout.svelte` and opened from the sidebar through `settingsDialog.open` (`state.svelte.ts`). There is no `/settings` route.

- **Layout**: grouped nav on the left (bits-ui `Tabs`, `orientation="vertical"`), one section per tab on the right. A section is a stack of `SettingsGroup` (titled surface) holding `SettingsRow`s (label + description left, control right; the row passes its label id to the control for `aria-labelledby`). `SettingsNote` is the amber line under a group for restart notices.
- **Modules nav group**: one tab per module definition returned by `get_global_configs_cmd` that has a global config to show; the group is omitted when there are none. `module-section.svelte` renders each config as a `LayeredRow`, skips `hidden` configs, disables `readonly` ones, and converts typed text with `parseConfigInput` (`lib/config-input.ts`), which rejects input that would be stored as a different value (non-integers, integers beyond ±(2^53 − 1), non-finite numbers inside JSON).
- **Layered settings** (MCP Server and module sections, whose values come from the `settings.json` files): `lib/layered-settings.ts` has the types (`SettingsSource`, `LayeredValue` — one setting as each source writes it) and the helpers `originOf`, `effectiveValue`, `valueSeenFrom`, `overriddenBy`, `withSource` (unit-tested in `layered-settings.test.ts`). `state.svelte.ts` holds `sources`, `target` (the source edits are saved to; defaults to the lowest file source, normally the user's) and `loadSources()`. `layered-row.svelte` wraps `SettingsRow` (through its optional `badge` snippet): it shows the value as seen from the target source, a badge with the source the effective value comes from (only when there is more than one source), "Overridden by workspace" when a higher source hides the target's value, and a Reset button that removes the key from the target source; it disables the control when the command line sets the value. With two file sources the dialog header shows a "Save to: User | Workspace" switch on those sections — never in the home workspace, where there is one.
- **Lifetime**: the sections mount when the dialog opens and read their initial values from the `getCoreSettings()` cache; the sources (`loadSources()`) and the layered values are loaded from the backend each time the dialog opens. Inactive tabs stay mounted (`Tabs.Content` only sets `hidden`), so don't put a display class on `Tabs.Content`.
- **Editor hotkeys**: `editor-canvas.svelte` listens for keys on the window, so its `handleKeydown` returns early while `settingsDialog.open`.

## Core Settings (Auto-Save)

- **`CORE_DEFAULTS`** (`core-settings-store.svelte.ts`): Exported `as const` object with all numeric/boolean setting defaults. `CoreSettingsStore` and the settings sections use it as fallback; `EditorState` reads from `coreSettingsStore` (runtime SSoT) for field initializers.
- **`coreSettingsStore`** (`core-settings-store.svelte.ts`): Reactive singleton — `EditorState` field initializers read from it (guaranteed initialized by `initGlobals()`), and subscribes via `$effect` + `untrack()` for runtime changes.
- **Auto-save pattern** (`components/settings/*-section.svelte`, `saveCoreSettings` in `helpers.ts`): All settings auto-save on change (`onCheckedChange`/`onchange`/`onValueChange`). `global_shortcut` saves the same way but shows a restart notice, because `tauri-plugin-global-shortcut` only reads it on startup.
- **`setCoreSettings(Partial<CoreSettings>)`** (`module.ts`): Merges into `_coreSettings` cache + updates `coreSettingsStore` optimistically before the backend IPC call.
- **UI settings vs workspace settings**: `CoreSettings` (Tauri store key `core`) holds UI and app-behavior settings only: `color_mode`, `run_in_background`, `shortcut_keys`, `snap_enabled`, `snap_grid_size`, `grid_gap`, `max_history_length`, `connection_opacity`. Settings that change how patches run, and the MCP server's, live in the layered `settings.json` files (`Mutex<Workspace>` managed state):
  - Sources: `get_settings_sources_cmd` returns `[{ source, path }]`, lowest precedence first (`path` is null for the command line).
  - Auto-start: `get_auto_start_patches_cmd` / `set_patch_auto_start_cmd` write the workspace's own source (`save_workspace`); `loadPatchInfos` fetches the list each time. Rename/move/delete keep it in step (`update_auto_start_patches*`, `remove_auto_start_patches`).
  - Global configs: the settings dialog loads `get_global_configs_cmd` each time it opens — per definition and key a `LayeredValue` `{ default, user?, workspace?, command_line? }` with the values **as written** — and `set_global_config_cmd(source, def_name, key, value | null)` writes one key to one source (`null` removes it), saves, then re-runs `apply_workspace_global_configs`, which rebuilds the running configs from the defaults plus the effective settings. `${VAR}` references therefore stay unexpanded in the file and the UI; only the running configs see the environment's values. Entries that cannot be applied (unknown module/key, unset variable) are logged as warnings and skipped.
  - MCP server: `get_mcp_server_settings_cmd` / `set_mcp_server_setting_cmd` (see "MCP Server (External Agent Editing)"); `set_core_settings_cmd` does not touch it.
  - The store's old `modules` key is no longer read and is left in place (it is the source for a manual migration).

## Undo/Redo (Command Pattern)

`history.svelte.ts` implements undo/redo via the Command pattern. `EditorState` holds a `CommandHistory` instance.

- **"command executes everything"**: `EditorState` methods create a `Command` and call `history.executeAndPush(cmd)`. Both initial execution and redo go through `Command.execute()`. Logic lives only in Command classes.
- **Special cases** (SvelteFlow acts first):
  - `onconnect`: SvelteFlow adds edge via `onbeforeconnect` → `handleOnConnect` finds the edge, does backend call, then `history.push(cmd)`.
  - Node drag/resize: SvelteFlow moves/resizes → `handleNodeDragStop`/`handleResizeEnd`/`handleFrameResizeEnd` create commands and `history.push()`.
- **ID remapping**: Backend assigns new IDs when modules are re-created (redo of Add, undo of Delete). `CommandHistory.redo()`/`undo()` propagates ID changes to remaining stack commands via `Command.remapId()`. Every command class that holds a module id implements `remapId`.
- **Config coalescing**: `pushCoalescing()` merges rapid config changes (same node+key within 500ms) into one undo entry.
- **Not undoable**: Viewport pan/zoom, snap toggle, patch start/stop, selection changes, backend-initiated config updates (`moduleEvent.configUpdated`).

Command classes (15): `AddModuleCommand`, `DeleteCommand` (modules, connections and frames; undoing the delete of a frame puts its modules back into it), `CutCommand` (extends Delete), `AddConnectionCommand`, `MoveNodesCommand` (also for Align/Distribute, and for a module going into or out of a frame), `ResizeNodeCommand`, `PasteCommand`, `UpdateConfigCommand`, `UpdateExtensionCommand` (also for the node title, an extension like the others), `BatchUpdateExtensionCommand` (multi-node color/port_colors via context menu), `ToggleDisabledCommand`, `ToggleShowErrCommand`, `AddFrameCommand`, `ResizeFrameCommand` (with the modules the new rectangle took in or let go), `UpdateFrameCommand` (name and key).

## $effect + $state: Avoiding Infinite Loops

When writing to `$state` inside `$effect`, always use `untrack()` to prevent read-write cycles:

```typescript
// BAD: .push() reads array (tracked) → mutates → re-triggers → infinite loop
$effect(() => {
  const { message, seq } = moduleEvent.error;
  if (!seq) return;
  errorMessages.push(message);
});

// GOOD: untrack prevents the write from creating a dependency
$effect(() => {
  const { message, seq } = moduleEvent.error;
  if (!seq) return;
  untrack(() => errorMessages.push(message));
});
```

Common traps: `.push()` on arrays, `x += 1` (reads then writes), reading `data` props then calling `updateNodeData`.

When tracking one `$state` but reading/writing another inside the same `$effect`, wrap the non-tracked operations in `untrack()`:

```typescript
// EditorHost pattern: track tabStore.tabs, but read/write flows without tracking
$effect(() => {
  const currentTabs = tabStore.tabs; // tracked dependency
  untrack(() => {
    // read/write flows here without creating dependency
    for (const tab of currentTabs) {
      if (!(tab.id in flows)) loadFlow(tab.id);
    }
  });
});
```

## Error Handling (Tauri IPC)

IPC errors in `EditorState` use `withErrorToast` (user actions → toast) or `withErrorLog` (background → console only) from `context.svelte.ts`. Loop methods aggregate errors into a single toast. Messages are in English.

## Frontend-Backend Communication

Frontend calls Rust via Tauri's `invoke()`. Commands are defined in `lib.rs` with `#[tauri::command]` and wrapped in `src/lib/modular_agent.ts`.

Backend emits events to frontend via two mechanisms:

1. **Module events** (`observer.rs`): Core engine events (`ModularAgentEvent`) relayed via broadcast channel. Events: `ma:module_config_updated`, `ma:module_error`, `ma:module_in`, `ma:module_out`, `ma:module_spec_updated`, `ma:module_status_changed`, and per patch `ma:patch_structure_changed`, `ma:patch_instances_changed`, `ma:patch_added`, `ma:patch_removed`, `ma:patch_renamed`, `ma:patch_saved`, `ma:patch_running_changed`. Listened globally in `shared.svelte.ts` via `$effect.root()`; `loaded-patches-store.svelte.ts` listens to the patch lifecycle ones as well.
2. **Patch list events** (`app.rs`): Desktop app emits `ma:patch_list_changed` directly from Tauri commands via `app.emit()`. Payload: `{ path: String }` (the parent directory that changed). Listened globally in `patch-tree-store.svelte.ts` via `$effect.root()`.

### State Owned by the Backend

Core holds the patches, and other clients change them (the MCP server, auto-start). Three rules keep the window in step:

- **The relay sends facts.** `observer.rs` forwards a core event as what happened (`ma:patch_added { origin, patch_id, name }`), not as what one view should do about it. `ma:patch_list_changed` is the exception that shows why: it means "re-read this folder on disk", so it says nothing about a patch that is loaded and has no file yet. The relay's `match` has no wildcard arm — the events no view shows are listed in an arm of their own — so a variant added to core does not compile here until the relay says what to do with it.
- **A view of backend state reads a store that re-reads on events**, not a SvelteKit `load` snapshot and not a copy it changes itself. `loadedPatchesStore` (`loaded-patches-store.svelte.ts`) is the patches core has loaded (`getPatchInfos` plus the workspace's auto-start list); it re-reads on `ma:patch_added`, `ma:patch_removed`, `ma:patch_renamed` and `ma:patch_running_changed`, and `/open_patches` shows it. It re-reads the whole list rather than applying the event, so it cannot drift.
- **Filter by origin only where the window changes its own state first** — the canvas (structure, configs, spec, run state) and the editor's saved mark, where our own echo would repeat what a command already did. Everything else takes events of every origin, ours included.

## Patch List Events

When the filesystem under the workspace's `.modular_agent/patches/` (`~/.modular_agent/patches/` by default) changes, the backend emits `ma:patch_list_changed` so the sidebar refreshes automatically.

| Command                   | Emit condition                                                                               |
| ------------------------- | -------------------------------------------------------------------------------------------- |
| `new_patch_with_name_cmd` | Always (saves empty `PatchSpec::default()` to disk immediately)                              |
| `save_as_patch_cmd`       | Always (uses `add_patch_with_name` to load spec into core engine + register name→ID mapping) |
| `save_patch_cmd`          | Only when file is new (`!patch_path_exists`)                                                 |
| `delete_patch_cmd`        | Always                                                                                       |
| `delete_folder_cmd`       | Always (the deleted folder's parent)                                                         |
| `import_patch_cmd`        | Always                                                                                       |
| `rename_patch_cmd`        | Always (also emits `ma:patch_renamed` if patch is open)                                      |
| `rename_folder_cmd`       | Always (also emits `ma:patch_renamed` per affected open patch)                               |

- **Rename as primitive**: `rename_patch(name, new_name)` and `rename_folder(path, new_path)` are the core methods; `move_patch` and `move_folder` are thin wrappers that compute `new_name` from `target_dir` + basename. The modules' saved values (core `saved.rs`, `<workspace>/.modular_agent/saved/`) follow the name: core's `rename_patch` moves them for a loaded patch, and both methods call `ma.rename_saved` for the patches that are not loaded (`patch_names_under` lists a renamed folder's). Deleting a patch leaves its values.
- **Delete**: `delete_folder(path)` only removes an **empty** folder (`remove_dir`) — a right-click lands on the wrong row too easily for a recursive delete to be safe, so a non-empty folder fails with "Delete its contents first". `delete_patch` refuses while the patch is running ("Stop it first", same policy as rename/move) and drops its `auto_start_patches` entry via `remove_auto_start_patches`. Neither prunes emptied ancestor directories (rename/move do) — deleting removes exactly the row that was clicked.
- **Ancestor notification**: When `save_patch_cmd` or `new_patch_with_name_cmd` creates a new subdirectory (via `create_dir_all`), an additional event is emitted for the grandparent directory.
- **Helper**: `parent_patch_path(name)` extracts the parent directory from a patch name (e.g., `"Cat/MyPatch"` → `"Cat"`).
- **Frontend**: `PatchTreeStore` (`patch-tree-store.svelte.ts`) is a singleton ViewModel with `$effect.root()` listener (same pattern as `SharedModuleEvents`). Refreshes the directory at `event.payload.path` if it is in the loaded `entries` record; otherwise walks up to the nearest loaded ancestor and refreshes that instead (a new folder appeared on disk — e.g. an MCP `save_patch` into a fresh subdirectory — and must show up in an already-loaded parent). Uses per-path request counter to discard stale responses from concurrent events. `nav-patches.svelte` is a pure View that reads `patchTreeStore.entries` — no direct Tauri event handling. Uses keyed `{#each entries as entry (entry)}` to preserve folder open/close state across refreshes.
- **Patch file list UI**: VS Code-style full-row interaction — indentation via `depth` prop and `padding-left` (formula: `8 + depth * 16` px) instead of nested margins, so the entire row (left edge to right edge) is clickable, draggable, and right-clickable. Hover uses `hover:bg-sidebar-accent`. Tooltip uses native `title` attribute with patch-relative path (not OS path).

## MCP Server (External Agent Editing)

`modular-agent-core`'s built-in MCP server (feature `mcp-server`) lets external AI agents (Claude Code, Codex) read and edit patches. Disabled by default.

- **Enabling**: Settings → MCP Server — auto-saving toggle + port input, stored as `mcp_server` in `settings.json` (layered; `enabled` default `false`, `port` default `8765`). `set_mcp_server_setting_cmd(source, key, value | null)` writes `enabled` or `port` to one source (`null` removes it), saves, then calls `apply_mcp_server()` in `settings.rs`, which stops/starts the server from `Workspace::mcp_server()` (the effective settings); `init_mcp_server()` starts it on launch from `RunEvent::Ready`. The desktop binds `127.0.0.1:<port>` itself and serves core's `mcp_router`; `RunningMcpServer` keeps the `McpServerHandle`, the shutdown token and the serve task, and stops them in that order (sessions first, or open SSE streams keep the graceful shutdown waiting). It lives in managed `McpServerState` (`tokio::sync::Mutex` held across the whole stop/start sequence — concurrent settings changes serialize, and enabled/port/token are re-read from the workspace inside the lock so the last caller applies the freshest state). To run two apps at once on different workspaces, give one a different port in its workspace settings or with `--settings '{"mcp_server":{"port":8766}}'`.
- **Token (backend-only)**: `mcp_server.token` may contain `${VAR}`, which `apply_mcp_server()` expands; when the server is enabled without a token, it generates one (32 random bytes, hex) and persists it. The server requires `Authorization: Bearer <token>` on every request (constant-time compare, 401 + `WWW-Authenticate: Bearer` otherwise). The frontend only ever reads the token: `get_mcp_server_settings_cmd` returns `{ enabled: LayeredValue, port: LayeredValue, token }`, the token being the effective one, expanded. The sole other writer is `regenerate_mcp_server_token_cmd`, which persists a fresh token, restarts the server with it, and returns it (old token dies immediately). A generated or regenerated token is written to the file source that currently sets the token, otherwise to the user settings (one token for every workspace); a token given with `--settings` cannot be regenerated (error). `mcp-section.svelte` reloads `get_mcp_server_settings_cmd` on mount and after each change and shows the token with a ready-to-copy connect command: `claude mcp add --transport http modular-agent http://127.0.0.1:<port>/mcp --header "Authorization: Bearer <token>"` (streamable HTTP, binds 127.0.0.1 only).
- **Module routes**: `apply_mcp_server()` merges core's `http_router` into the same Router — the routes linked crates register, i.e. the llm crate's OpenAI-compatible `/v1` (Chat Completions Listener / Reply) — with the same token and the server's shutdown token. So `/v1` is served only while the MCP server is enabled, and its API key is the MCP token.
- **Tools** (23, defined in core `src/mcp_server.rs`): `list_module_definitions`, `get_module_definition`, `list_patches`, `create_patch`, `get_patch_spec`, `get_patch_instances`, `add_module`, `update_module_spec`, `set_module_configs`, `remove_module`, `add_connection`, `remove_connection`, `add_frame`, `update_frame`, `remove_frame`, `set_module_frame`, `save_patch`, `start_patch`, `stop_patch`, `clear_saved`, `write_channel`, `get_module_errors`, `get_external_outputs`. Failures a module can fix itself return `is_error` tool results with corrective hints (valid handle lists, `PatchNameExists` guidance), not protocol errors. The two polling tools read a shared 200-entry ring of `ModuleError` events and `ChannelUpdated` events of process-wide channels; `latest_seq` is the seq of the last _returned_ record (echoes `since_seq` on an empty page) — cursor semantics, not a global counter — plus a `dropped` count for broadcast-lag losses.
- **Origin convention**: every core mutation entry point stamps `EventEnvelope.origin` via `ModularAgent::with_origin` — `"desktop"` (tauri-plugin handle), `"mcp"` (MCP server handles), `None` (module runtime internal). `shared.svelte.ts` defines `isExternalOrigin(origin)`: anything but `"desktop"` is external (null counts as external). Self-echo filtering is purely origin-based — there are no frontend suppression wrappers around the plugin APIs.
- **Event relay** (`observer.rs`): subscribes to `EventEnvelope`s and forwards `origin` in every Tauri payload. Besides the four module events, it relays `PatchStructureChanged` → `ma:patch_structure_changed { origin, patch_id }`, `PatchRemoved` → `ma:patch_removed { origin, patch_id, name }`, `PatchRenamed` → `ma:patch_renamed` plus `ma:patch_list_changed` for old/new parent folders, `PatchAdded` → `ma:patch_added { origin, patch_id, name }` and `PatchSaved` → `ma:patch_saved { origin, patch_id, name }`, each with `ma:patch_list_changed { path }` via `parent_patch_path` when the patch has a name — so MCP-side create/save/rename refresh the sidebar, a patch created over MCP shows up in Open Patches before it has a file, and an MCP `save_patch` clears the unsaved mark of an open tab (`sharedPatchEvents.saved` → `history.markSaved()`; a merge that only catches up with what that save wrote leaves the mark alone). `ma:patch_removed` for an open tab calls `closeTabAndNavigate(patch_id)`; editor-host cleanup then unloads the already-removed patch idempotently. Like `ma:patch_renamed`, it is deliberately **not** origin-filtered — a sidebar delete arrives as our own `"desktop"` echo, and this is the only path that closes the tab. The only other desktop-origin removal is `close_patch` (fired _after_ the tab is gone), so it no-ops.
- **Name index in core**: core owns the name→ID mapping (`patch_names`, `find_patch_id_by_name`); the desktop keeps no map of its own. Name collisions on create/rename fail with `Error::PatchNameExists`, surfaced to the UI (and hinted to MCP callers). `ModularAgentApp::open_patch` returns the live instance when the name is already loaded in core (e.g. MCP-created) instead of loading a duplicate from the file; `close_patch` calls core `remove_patch` (idempotent). `remove_module` also removes spec-only modules (unknown definitions, no runtime instance) and still emits `PatchStructureChanged`. `get_patch_spec` keeps spec-only modules (it overlays live specs onto the stored entries rather than rebuilding from instances, so a save cannot drop them), and `update_module_spec` / `set_module_configs` fall back to patching the stored spec entry when there is no instance.
- **Diff merge (external edit → canvas)**: core emits `PatchStructureChanged { patch_id }` from all structure mutations (incl. `update_module_spec` when the patch has non-`configs` keys) → `shared.svelte.ts` bumps `sharedPatchEvents.structureChanged[patch_id]` (per-patch seq, external origins only) → each `EditorState` `$effect` compares against `lastStructureSeq` (initialized from `baseStructureSeq`, captured by the host _before_ the flow fetch — a reopened tab doesn't replay old events, a change landing mid-fetch still merges) → 300ms debounce (`scheduleExternalMerge`, re-arms while a drag/resize/command is in flight) → `applyExternalChanges()` fetches `getPatchInfo` + `getPatchSpec`, then re-checks after the IPC awaits: `mergeGen` generation token (newest run wins), tab still open, and `history.mutationSeq` unchanged (a local edit that landed mid-fetch discards the stale snapshot and re-arms) → `reconcileFlow()` (`merge.ts`) merges the fetched flow identity-preservingly — nodes keyed by node id, frames included (unchanged nodes keep their object, array order, and `selected`; a change of frame is a change of `parentId`), edges keyed by connection tuple — and returns `removedModuleIds`/`removedConnKeys`, a removed frame being in the former under its node id. On change: apply nodes/edges, `history.purgeInvalidated(...)`, `savedIndex = -1` (backend diverged from last save). Undo history and selection survive. Any merge failure falls back to `reloadFromBackend()` — full `patchToFlow` rebuild + `history.clear()`.
- **Undo purge policy**: `CommandHistory.purgeInvalidated` runs `Command.pruneExternalRemovals(removedModuleIds, removedConnKeys)` over both stacks; returning `false` drops the command, and commands may instead trim themselves partially — `MoveNodesCommand`/`BatchUpdateExtension`/`ToggleDisabled`/`ToggleShowErr`-style commands filter their per-node deltas (dropped only when empty), `DeleteCommand`/`PasteCommand` filter saved edges by `removedConnKeys` but drop entirely if a saved node (or an endpoint of a saved edge) was removed, single-node commands (config/extension/resize) drop when their node is gone. Commands without the hook are untouched.
- **Cargo note**: `src-tauri/Cargo.toml` enables the `mcp-server`, `mcp-http-client` and `workspace` features on `modular-agent-core`. core and the Tauri plugin are in-tree workspace dependencies, and out-of-tree modules reach core by path from their `custom_modules/` clone, so nothing in the workspace patches crates.io. ma-config codegen keeps the feature on regen.

## Module Plugins

Module functionality is provided by external crates linked in `lib.rs`:

- `modular-agent-llm` - LLM integrations
- `modular-agent-std` - Standard utilities
- `modular-agent-web`, `modular-agent-slack`, `modular-agent-sqlx`, etc.

std / llm are in-tree (`crates/`) and linked as workspace dependencies. The rest are
cloned from their own repositories into `custom_modules/` at the workspace root and linked
from there by ma-config.

## Custom Build (ma-config)

`tools/ma-config/` at the workspace root is a TUI wizard for selecting which module packages a build links. It serves both apps: `ma-config desktop` and `ma-config cli`.

- Codegen generates `src-tauri/src/modules.rs` (do not edit manually) and updates `src-tauri/Cargo.toml`; `lib.rs` has `mod modules;` to link them.
- Selected modules that ship a shared library (`native_libs` in their `ma-registry.yaml`, e.g. DuckDB) get `src-tauri/tauri.{windows,linux,macos}.conf.json`, which Tauri merges into `tauri.conf.json`: Windows / Linux as `bundle.resources` (next to the exe; `/usr/lib/<productName>/` on Linux, on the rpath set in `build.rs`), macOS as `bundle.macOS.frameworks`. The files are generated and gitignored — ma-config rewrites them every run and deletes them when the selection needs none, so platform-specific settings cannot go there. The paths point at `target/native-libs/`, where the module crate's build script copies the library; it declares `links` so that copy happens before tauri-build checks the resources.
- core and the Tauri plugin are in-tree and always linked, so they are not selectable. In-tree modules (std / llm) are emitted as path dependencies; a feature override adds `default-features = false`. They have no `[workspace.dependencies]` entry: cargo ignores a member's `default-features = false` unless the workspace entry sets it, and an entry that sets it would strip the defaults from every plain `workspace = true` line.
- Out-of-tree modules are emitted as `path = "../../../custom_modules/<name>"` — clone them there by hand first (`custom_modules/README.md` lists the repositories), since the wizard only offers clones that exist; ma-config fails pointing at that README when a selected clone has gone missing, and with a fix-up message when a clone still depends on `modular-agent-core` from crates.io (two copies of core, no visible modules). Custom modules outside the registry keep an inline `path` of their own in `[dependencies]`.
- Configuration is saved to `apps/desktop/ma-config.toml` (gitignored) with paths relative to the workspace root. The catalog is split: `tools/ma-config/registry.yaml` lists the in-tree modules (std / llm) only, and each out-of-tree crate carries its own entry — description, features, conflicts, default selection — in an `ma-registry.yaml` at the root of its clone, which the wizard picks up by scanning `custom_modules/`.
- The selection lives only in `ma-config.toml`; the app's `Cargo.toml`, `modules.rs` and `Cargo.lock` changes are derived from it. To move a checkout with a selection to another commit, discard those changes (`git restore .`), check out, and regenerate with `ma-config <app> --apply` — don't carry them across in a stash.

## HTML Sanitization

All `{@html}` rendering must go through `src/lib/sanitize.ts`:

- **`sanitizeHtml(html)`**: DOMPurify with restricted ALLOWED_TAGS/ALLOWED_ATTR. Use for HTML content from modules.
- **`renderMarkdown(raw)`**: `marked.parse()` then `sanitizeHtml()`. Use for markdown content.
- **`escapeHtml(str)`**: Text escaping (`<` → `&lt;` etc.). Use for plain-text fields interpolated into HTML strings (e.g., tool names, thinking text).
- **`isSafeImageSrc(src)`**: Validates image URL schemes (`data:image/`, `https://`, `http://` only).
- **Link safety**: DOMPurify `afterSanitizeAttributes` hook auto-adds `target="_blank" rel="noopener noreferrer"` to all `<a>` tags. Global click handler in `+layout.svelte` intercepts `https?://` links and opens them via `openUrl()` from `@tauri-apps/plugin-opener`.

## Markdown Styling

- Scoped CSS with `:global()` selectors per component — `@tailwindcss/typography` is NOT installed, do not use `prose` classes.
- Dark-mode-aware colors use CSS variables: `var(--muted)` for code backgrounds, `var(--link-color)` for links, `var(--border)` for borders, `var(--muted-foreground)` for subdued text.
- When rendering `{@html}` with block-level content (`<p>`, `<pre>`, etc.), the container must be a `<div>`, not `<p>` — browsers auto-close `<p>` on nested block elements, breaking DOM structure and scoped CSS.

## Logging

`logging.rs` installs a `tracing` subscriber that writes to stdout, to a log file and to the in-app log viewer. The backend's own code uses the `tracing` macros; the libraries' `log` records reach the subscriber through `tracing-log`.

- **Install**: `logging::plugin()` is the first plugin registered in `lib.rs`. It is a plugin only so that the subscriber is in place before the other plugins are set up; it needs the app handle for the log directory and the webview. What fails before that (the instance claim, choosing the workspace) is printed to stderr.
- **Filter**: `RUST_LOG`, else the default: info from everything, debug from the app's own crate in debug builds, debug for `modular_agent::patch`, errors only from tao's event loop runner, and only the errors of core's execution trace (`modular_agent::trace`, see core's CLAUDE.md), which say where they happened: a module's failed `process()` or `start()` is in the log through them and nowhere else. `RUST_LOG=info,modular_agent::trace=debug` turns the whole trace on, values included.
- **Outputs**: three fmt layers. A span is written as a `close` line when it ends, and the lines written inside a span carry its fields.
  - stdout.
  - Log file: `<app name>.<date>.log` in the platform's log directory (`appLogDir()`), one a day, the last 7 kept.
  - Webview: each formatted line is emitted as `ma:log { level, message }`, `level` being 1 (trace) to 5 (error). The line has no time and no level; the viewer shows its own.
- **Log node records**: `observer.rs` writes `ModularAgentEvent::ModuleLog` under target `modular_agent::patch` (the same target as `ma`), as `"<module_id>: <message>"` at the node's level. No module title lookup: a Log node emits while holding its module lock.
- **Frontend** (`log-store.svelte.ts`): `initLogging()` is called in root `+layout.svelte` `onMount`. It:
  1. Listens for `ma:log` and puts each line into the reactive `LogStore`, printing it with the original console methods
  2. Monkey-patches `console.log/info/warn/error/debug` to forward to the backend with `log_cmd(level, message)`, which logs the line under target `webview` — so it comes back as `ma:log` like any other line; the original console methods are what keeps that from looping
- **Log viewer** (`/logs`): Displays `logStore.entries` with level filtering, text search, auto-scroll, and "Open Log Folder" button.

## Toast Notifications

`svelte-sonner` for toast. Import `<Toaster />` from `$lib/components/ui/sonner` (not `svelte-sonner` directly) — includes dark mode and Windows titlebar offset.

## Tauri Plugin Setup Checklist

When adding a new Tauri plugin:

1. `src-tauri/Cargo.toml` — Add dependency (use `[target.cfg(...)]` for desktop-only plugins)
2. `src-tauri/src/lib.rs` — Register with `.plugin()`
3. `src-tauri/capabilities/default.json` — Add permissions (some commands like `opener:allow-open-path` need scoped permissions with `allow: [{ "path": "..." }]`)
4. `package.json` — Add `@tauri-apps/plugin-*` JS binding
