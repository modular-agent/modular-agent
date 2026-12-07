<script lang="ts">
  import type { Snippet } from "svelte";

  import { Handle, Position } from "@xyflow/svelte";
  import { toast } from "svelte-sonner";
  import type { ModuleConfigSpec } from "tauri-plugin-modular-agent-api";

  import { Button } from "$lib/components/ui/button/index.js";
  import { Input } from "$lib/components/ui/input/index.js";
  import { Switch } from "$lib/components/ui/switch/index.js";
  import { Textarea } from "$lib/components/ui/textarea/index.js";
  import { parseConfigInput } from "$lib/config-input";
  import { inferTypeForDisplay } from "$lib/module";
  import { isSafeImageSrc, renderMarkdown, sanitizeHtml } from "$lib/sanitize";

  import { getConfigWidget } from "./custom-ui/registry";
  import MarkdownInput from "./markdown-input.svelte";
  import Messages from "./messages.svelte";
  import PortLight from "./port-light.svelte";

  type Props = {
    name: string;
    value: any;
    configSpec: ModuleConfigSpec | undefined;
    // Shows the value without an input for it, whatever the config spec says.
    readonly?: boolean;
    // Seq of the last value that arrived over a connection into this config.
    lightSeq?: number;
    updateConfig: (key: string, value: any) => void;
  };

  let { name, value, configSpec, readonly = false, lightSeq, updateConfig }: Props = $props();

  // While the input is focused, the value prop is frozen at its focus-time
  // value so external config updates (wire deliveries, MCP edits, other
  // windows) can't clobber the in-progress draft; blur restores the live
  // value. One flag suffices — each instance renders a single config.
  let focused = $state(false);
  let frozen = $state<any>();

  // JSON text that was rejected. It is shown in place of the config value
  // until it is corrected or discarded with Escape, so neither blur nor an
  // external update replaces what was typed.
  let draft = $state<string>();

  // True once the field has been typed in since it got focus or since the edit
  // was cancelled. Escape has something to cancel only then, and `change` sends
  // only then: putting the config value back changes the field, so the browser
  // may still fire `change` on blur, and sending at that point would turn a
  // cancel into an update, or overwrite a config that changed since with the
  // value shown at Escape.
  let edited = false;

  // Escape drops what was typed since the last send, and a rejected draft, and
  // shows the config value (`text`) again. During IME composition Escape only
  // cancels the conversion.
  function cancelEdit(
    evt: KeyboardEvent & { currentTarget: HTMLInputElement | HTMLTextAreaElement },
    text: string,
  ) {
    if (evt.isComposing || !(edited || draft !== undefined)) return;
    evt.preventDefault();
    draft = undefined;
    frozen = value;
    // Written to the element too: when `frozen` already holds this value the
    // bound expression does not change and the typed text would stay. The
    // input event tells the field's own binding, which otherwise keeps the
    // typed text and ignores a later config update that happens to equal it.
    const field = evt.currentTarget;
    field.value = text;
    field.dispatchEvent(new Event("input", { bubbles: true }));
    edited = false;
  }

  // The number typed into `input`. A rejected entry is reported and the field
  // goes back to the config value.
  function readNumber(
    type: "integer" | "number",
    input: HTMLInputElement,
    current: unknown,
  ): number | undefined {
    const parsed = parseConfigInput(type, input.value);
    if (parsed.ok) return parsed.value as number;
    toast.error(parsed.message);
    input.value = String(current ?? "");
    return undefined;
  }

  function commitJson(key: string, text: string) {
    const parsed = parseConfigInput("json", text);
    if (!parsed.ok) {
      draft = text;
      toast.error(parsed.message);
      return;
    }
    if (draft !== undefined) {
      // The field was showing the draft, not the frozen value: show what was
      // just saved rather than the value from before the edit.
      draft = undefined;
      frozen = parsed.value;
    }
    updateConfig(key, parsed.value);
  }

  const CONFIG_HANDLE_STYLE =
    "width: 10px; height: 10px; background-color: #fff; border: 2px solid #fff;";

  const displayRenderers: Record<string, Snippet<[any]>> = {
    undefined: displayEmpty,
    null: displayEmpty,
    boolean: displayBoolean,
    integer: displayNumber,
    number: displayNumber,
    string: displayString,
    password: displayPassword,
    text: displayText,
    html: displayHtml,
    image: displayImage,
    object: displayObject,
    message: displayMessages,
    messages: displayMessages,
    markdown: displayMarkdown,
    default: displayObject,
  };

  const inputRenderers: Record<string, Snippet<[string, any]>> = {
    unit: inputUnit,
    boolean: inputBoolean,
    integer: inputInteger,
    number: inputNumber,
    string: inputString,
    password: inputPassword,
    text: inputText,
    array: inputObject,
    object: inputObject,
    markdown: inputMarkdown,
    default: inputDefault,
  };
</script>

{#snippet displayEmpty()}
  <div class="flex-none border-none p-2">&nbsp;</div>
{/snippet}

{#snippet displayBoolean(value: boolean)}
  {#if value}
    <div class="flex-none border-none p-2">true</div>
  {:else}
    <div class="flex-none border-none p-2">false</div>
  {/if}
{/snippet}

{#snippet displayNumber(value: number)}
  <div class="flex-none border-none p-2">{value}</div>
{/snippet}

{#snippet displayString(value: string)}
  <Input
    type="text"
    class="nodrag nowheel flex-none border-none shadow-none text-wrap"
    spellcheck="false"
    {value}
    onkeydown={(evt) => {
      if (evt.ctrlKey && (evt.key === "a" || evt.key === "c")) {
        return;
      }
      evt.preventDefault();
    }}
  />
{/snippet}

{#snippet displayPassword(value: string)}
  <Input
    class="nodrag flex-none border-none shadow-none"
    type="password"
    {value}
    onkeydown={(evt) => {
      evt.preventDefault();
    }}
  />
{/snippet}

{#snippet displayText(value: string)}
  <Textarea
    class="nodrag nowheel flex-1 border-none shadow-none text-wrap"
    spellcheck="false"
    {value}
    onkeydown={(evt) => {
      if (evt.ctrlKey && (evt.key === "a" || evt.key === "c")) {
        return;
      }
      evt.preventDefault();
    }}
  />
{/snippet}

{#snippet displayHtml(value: any)}
  <div class="nodrag nowheel flex-1 border-none shadow-none module-config-html">
    {@html sanitizeHtml(typeof value === "string" ? value : String(value ?? ""))}
  </div>
{/snippet}

{#snippet displayMarkdown(value: any)}
  {@const raw = typeof value === "string" ? value : String(value ?? "")}
  {@const html = renderMarkdown(raw)}
  <div class="nodrag nowheel flex-1 border-none shadow-none module-config-html">
    {@html html}
  </div>
{/snippet}

{#snippet displayImage(value: string)}
  {#if isSafeImageSrc(value)}
    <img class="flex-1 object-scale-down" src={value} alt="" draggable="false" />
  {:else}
    <div class="flex-none border-none p-2 text-muted-foreground">
      Blocked image: unsafe URL scheme
    </div>
  {/if}
{/snippet}

{#snippet displayObject(value: any)}
  <Textarea
    class="nodrag nowheel flex-1 text-wrap"
    spellcheck="false"
    value={JSON.stringify(value, null, 2)}
    onkeydown={(evt) => {
      if (evt.ctrlKey && (evt.key === "a" || evt.key === "c")) {
        return;
      }
      evt.preventDefault();
    }}
  />
{/snippet}

{#snippet displayMessages(value: any)}
  <Messages messages={value} />
{/snippet}

{#snippet displayItem(ty: string | null, v: any)}
  {@const renderer = displayRenderers[ty ?? "default"] ?? displayRenderers.default}
  {@render renderer(v)}
{/snippet}

{#snippet display(name: string, v: any, configSpec: ModuleConfigSpec | undefined)}
  {#if configSpec?.hide_title !== true}
    <h3 class="flex-none">{configSpec?.title || name}</h3>
  {/if}
  {@render displayValue(v, configSpec)}
{/snippet}

{#snippet displayValue(v: any, configSpec: ModuleConfigSpec | undefined)}
  {@const ty = inferTypeForDisplay(configSpec, v)}
  {#if v instanceof Array && ty !== "object" && ty !== "message"}
    <div class="flex-none flex flex-col gap-2">
      {#each v as item}
        {@render displayItem(ty, item)}
      {/each}
    </div>
  {:else}
    {@render displayItem(ty, v)}
  {/if}
{/snippet}

{#snippet inputUnit(key: string, v: any)}
  <Button class="nodrag flex-none" onclick={() => updateConfig(key, {})} variant="outline" />
{/snippet}

{#snippet inputBoolean(key: string, v: boolean)}
  <Switch class="nodrag flex-none" checked={v} onCheckedChange={() => updateConfig(key, !v)} />
{/snippet}

{#snippet inputInteger(key: string, v: number)}
  <Input
    type="number"
    class="nodrag flex-none bg-module-input shadow-none"
    value={focused ? frozen : v}
    onfocus={() => {
      frozen = v;
      focused = true;
    }}
    onblur={() => {
      focused = false;
      edited = false;
    }}
    oninput={() => (edited = true)}
    onkeydown={(evt) => {
      if (evt.key === "Enter") {
        let intValue = readNumber("integer", evt.currentTarget, v);
        if (intValue !== undefined) {
          updateConfig(key, intValue);
        }
      } else if (evt.key === "Escape") {
        cancelEdit(evt, String(v ?? ""));
      }
    }}
    onchange={(evt) => {
      if (!edited) return;
      let intValue = readNumber("integer", evt.currentTarget, v);
      if (intValue !== undefined) {
        if (intValue !== v) {
          updateConfig(key, intValue);
        }
      }
    }}
  />
{/snippet}

{#snippet inputNumber(key: string, v: number)}
  <Input
    class="nodrag flex-none bg-module-input shadow-none"
    type="text"
    value={focused ? frozen : v}
    onfocus={() => {
      frozen = v;
      focused = true;
    }}
    onblur={() => {
      focused = false;
      edited = false;
    }}
    oninput={() => (edited = true)}
    onkeydown={(evt) => {
      if (evt.key === "Enter") {
        let numValue = readNumber("number", evt.currentTarget, v);
        if (numValue !== undefined) {
          updateConfig(key, numValue);
        }
      } else if (evt.key === "Escape") {
        cancelEdit(evt, String(v ?? ""));
      }
    }}
    onchange={(evt) => {
      if (!edited) return;
      let numValue = readNumber("number", evt.currentTarget, v);
      if (numValue !== undefined) {
        if (numValue !== v) {
          updateConfig(key, numValue);
        }
      }
    }}
  />
{/snippet}

{#snippet inputString(key: string, v: string)}
  <Input
    class="nodrag flex-none bg-module-input shadow-none"
    spellcheck="false"
    type="text"
    value={focused ? frozen : v}
    onfocus={() => {
      frozen = v;
      focused = true;
    }}
    onblur={() => {
      focused = false;
      edited = false;
    }}
    oninput={() => (edited = true)}
    onkeydown={(evt) => {
      if (evt.key === "Enter") {
        updateConfig(key, evt.currentTarget.value);
      } else if (evt.key === "Escape") {
        cancelEdit(evt, String(v ?? ""));
      }
    }}
    onchange={(evt) => {
      if (edited && evt.currentTarget.value !== v) {
        updateConfig(key, evt.currentTarget.value);
      }
    }}
  />
{/snippet}

{#snippet inputPassword(key: string, v: string)}
  <Input
    class="nodrag flex-none bg-module-input shadow-none"
    type="password"
    value={focused ? frozen : v}
    onfocus={() => {
      frozen = v;
      focused = true;
    }}
    onblur={() => {
      focused = false;
      edited = false;
    }}
    oninput={() => (edited = true)}
    onkeydown={(evt) => {
      if (evt.key === "Enter") {
        updateConfig(key, evt.currentTarget.value);
      } else if (evt.key === "Escape") {
        cancelEdit(evt, String(v ?? ""));
      }
    }}
    onchange={(evt) => {
      if (edited && evt.currentTarget.value !== v) {
        updateConfig(key, evt.currentTarget.value);
      }
    }}
  />
{/snippet}

{#snippet inputText(key: string, v: string)}
  <Textarea
    class="nodrag nowheel flex-1 bg-module-input shadow-none"
    spellcheck="false"
    value={focused ? frozen : v}
    onfocus={() => {
      frozen = v;
      focused = true;
    }}
    onblur={() => {
      focused = false;
      edited = false;
    }}
    oninput={() => (edited = true)}
    onkeydown={(evt) => {
      if (evt.ctrlKey && evt.key === "Enter") {
        evt.preventDefault();
        updateConfig(key, evt.currentTarget.value);
      } else if (evt.key === "Escape") {
        cancelEdit(evt, String(v ?? ""));
      }
    }}
    onchange={(evt) => {
      if (edited && evt.currentTarget.value !== v) {
        updateConfig(key, evt.currentTarget.value);
      }
    }}
  />
{/snippet}

{#snippet inputMarkdown(key: string, v: any)}
  <MarkdownInput name={key} value={v ?? ""} {updateConfig} />
{/snippet}

{#snippet inputObject(key: string, v: any)}
  <Textarea
    class="nodrag nowheel flex-1 bg-module-input shadow-none"
    spellcheck="false"
    aria-invalid={draft !== undefined}
    value={draft ?? JSON.stringify(focused ? frozen : v, null, 2)}
    onfocus={() => {
      frozen = v;
      focused = true;
    }}
    onblur={() => {
      focused = false;
      edited = false;
    }}
    oninput={() => (edited = true)}
    onkeydown={(evt) => {
      if (evt.ctrlKey && evt.key === "Enter") {
        evt.preventDefault();
        commitJson(key, evt.currentTarget.value);
      } else if (evt.key === "Escape") {
        cancelEdit(evt, JSON.stringify(v, null, 2) ?? "");
      }
    }}
    onchange={(evt) => {
      if (edited) {
        commitJson(key, evt.currentTarget.value);
      }
    }}
  />
{/snippet}

{#snippet inputDefault(key: string, v: any)}
  <Textarea
    class="nodrag nowheel flex-1 bg-module-input shadow-none"
    spellcheck="false"
    value={JSON.stringify(v, null, 2)}
    disabled
  />
{/snippet}

{#if configSpec?.hidden === true || configSpec?.detail === true}
  <!-- Hidden or detail-only, do not render anything -->
{:else if configSpec?.readonly === true}
  {@const Widget = getConfigWidget(configSpec.type)}
  {#if Widget}
    <Widget configKey={name} {value} {configSpec} readonly={true} {updateConfig} />
  {:else}
    {@render display(name, value, configSpec)}
  {/if}
{:else}
  {@const ty = configSpec?.type}
  <div class="flex-none relative flex items-center">
    {#if configSpec?.hide_title !== true}
      <h3 class="ml-3">{configSpec?.title || name}</h3>
      <Handle
        id="config:{name}"
        type="target"
        position={Position.Left}
        style={`top: 50%; left: 2px; ${CONFIG_HANDLE_STYLE}`}
      >
        <PortLight seq={lightSeq} />
      </Handle>
    {/if}
  </div>
  {@const Widget = configSpec && getConfigWidget(ty)}
  {#if Widget && configSpec}
    <Widget configKey={name} {value} {configSpec} {readonly} {updateConfig} />
  {:else if readonly && ty === "unit"}
    <Button class="nodrag flex-none" variant="outline" disabled />
  {:else if readonly}
    {@render displayValue(value, configSpec)}
  {:else}
    {@const renderInput = inputRenderers[ty ?? "default"] ?? inputRenderers.default}
    {@render renderInput(name, value)}
  {/if}
{/if}

<style>
  .module-config-html :global(p) {
    margin-bottom: 0.4rem;
  }
  .module-config-html :global(code) {
    background-color: var(--md-code-bg, var(--muted));
    padding: 0.1rem 0.3rem;
    border-radius: 0.2rem;
    font-size: 0.85em;
  }
  .module-config-html :global(pre) {
    background-color: var(--md-code-bg, var(--muted));
    padding: 0.5rem;
    border-radius: 0.3rem;
    overflow-x: auto;
    margin-bottom: 0.4rem;
  }
  .module-config-html :global(pre code) {
    background-color: transparent;
    padding: 0;
  }
  .module-config-html :global(a) {
    color: var(--link-color);
    text-decoration: underline;
  }
  .module-config-html :global(a:hover) {
    opacity: 0.8;
  }
  .module-config-html :global(blockquote) {
    border-left: 3px solid var(--md-border, var(--border));
    padding-left: 0.75rem;
    margin-left: 0;
    margin-bottom: 0.4rem;
    color: var(--md-muted-fg, var(--muted-foreground));
  }
  .module-config-html :global(ul),
  .module-config-html :global(ol) {
    padding-left: 1.5rem;
    margin-bottom: 0.4rem;
  }
  .module-config-html :global(li) {
    margin-bottom: 0.1rem;
  }

  .module-config-html :global(table) {
    border-collapse: separate;
    border-spacing: 0;
  }

  .module-config-html :global(th) {
    text-align: left;
    font-weight: 700;
    border-bottom: 1.5px solid var(--md-border, var(--border));
    padding-bottom: 0.35rem;
  }

  .module-config-html :global(td) {
    text-align: left;
  }

  .module-config-html :global(th),
  .module-config-html :global(td) {
    padding: 0;
  }

  .module-config-html :global(th:not(:first-child)),
  .module-config-html :global(td:not(:first-child)) {
    padding-left: 1rem;
  }

  .module-config-html :global(tbody td) {
    padding-top: 0.35rem;
  }
</style>
