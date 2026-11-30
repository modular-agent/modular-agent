<script lang="ts">
  import { writeText } from "@tauri-apps/plugin-clipboard-manager";

  import { onMount } from "svelte";

  import { toast } from "svelte-sonner";

  import { Button } from "$lib/components/ui/button/index.js";
  import { Input } from "$lib/components/ui/input/index.js";
  import { Switch } from "$lib/components/ui/switch/index.js";
  import { effectiveValue } from "$lib/layered-settings";
  import {
    getMcpServerSettings,
    regenerateMcpServerToken,
    setMcpServerSetting,
    type McpServerSettings,
  } from "$lib/modular_agent";

  import { blurOnEnter } from "./helpers";
  import LayeredRow from "./layered-row.svelte";
  import SettingsGroup from "./settings-group.svelte";
  import SettingsRow from "./settings-row.svelte";
  import { settingsDialog } from "./state.svelte";

  let mcp = $state<McpServerSettings | null>(null);

  const token = $derived(mcp?.token ?? "");
  const mcpConnectCommand = $derived(
    mcp
      ? `claude mcp add --transport http modular-agent http://127.0.0.1:${effectiveValue(mcp.port)}/mcp` +
          (token ? ` --header "Authorization: Bearer ${token}"` : "")
      : "",
  );

  async function refresh() {
    try {
      mcp = await getMcpServerSettings();
    } catch (e) {
      console.error("Failed to load MCP server settings:", e);
    }
  }

  onMount(refresh);

  // Saves one setting to the source being edited; null removes it there.
  // Silent on success, toast on error. The backend error is shown as the
  // description: it distinguishes an actual save failure from "saved, but
  // applying failed" (e.g. the port is already in use).
  async function save(key: "enabled" | "port", value: boolean | number | null) {
    try {
      await setMcpServerSetting(settingsDialog.target, key, value);
    } catch (e) {
      toast.error("Failed to apply settings", { description: String(e) });
      console.error("Failed to apply settings:", e);
    }
    // After a failure too: the value may have been saved all the same. And
    // the backend generates the token on the first enable.
    await refresh();
  }

  // A cleared number input is not a port; put the shown value back instead of
  // saving.
  function savePort(input: HTMLInputElement, shown: number) {
    const port = input.valueAsNumber;
    if (!Number.isInteger(port) || port < 1 || port > 65535) {
      toast.error("MCP server port must be an integer between 1 and 65535");
      input.value = String(shown);
      return;
    }
    void save("port", port);
  }

  async function regenerateToken() {
    try {
      const fresh = await regenerateMcpServerToken();
      toast.success("MCP server token regenerated", { description: fresh });
    } catch (e) {
      toast.error("Failed to regenerate token", { description: String(e) });
      console.error("Failed to regenerate token:", e);
    }
    await refresh();
  }

  async function copyToClipboard(text: string) {
    try {
      await writeText(text);
      toast.success("Copied to clipboard");
    } catch (e) {
      toast.error("Failed to copy");
      console.error("Failed to copy:", e);
    }
  }
</script>

{#snippet codeValue(labelId: string, text: string, width: string)}
  <code
    aria-labelledby={labelId}
    class={[width, "overflow-x-auto rounded bg-background px-2 py-1.5 text-xs whitespace-nowrap"]}
  >
    {text}
  </code>
{/snippet}

{#if mcp}
  <div class="space-y-8">
    <SettingsGroup title="Server">
      <LayeredRow
        label="Enable MCP Server"
        value={mcp.enabled}
        onreset={() => save("enabled", null)}
      >
        {#snippet children(labelId, shown, locked)}
          <Switch
            aria-labelledby={labelId}
            checked={shown}
            onCheckedChange={(checked) => save("enabled", checked)}
            disabled={locked}
          />
        {/snippet}
      </LayeredRow>
      <LayeredRow
        label="Port"
        description="1–65535"
        value={mcp.port}
        onreset={() => save("port", null)}
      >
        {#snippet children(labelId, shown, locked)}
          <Input
            aria-labelledby={labelId}
            type="number"
            min={1}
            max={65535}
            value={shown}
            onchange={(e) => savePort(e.currentTarget, shown)}
            onkeydown={blurOnEnter}
            disabled={locked}
            class="w-24"
          />
        {/snippet}
      </LayeredRow>
    </SettingsGroup>

    <SettingsGroup title="Connection">
      <SettingsRow
        label="Access Token"
        description={token ? null : "Generated when the server is enabled."}
      >
        {#snippet children(labelId)}
          {#if token}
            {@render codeValue(labelId, token, "w-64")}
          {/if}
          <Button
            type="button"
            variant="ghost"
            size="sm"
            class="h-8 px-2 text-xs"
            disabled={!token}
            onclick={() => copyToClipboard(token)}
          >
            Copy
          </Button>
          <Button
            type="button"
            variant="ghost"
            size="sm"
            class="h-8 px-2 text-xs"
            onclick={regenerateToken}
          >
            Regenerate
          </Button>
        {/snippet}
      </SettingsRow>
      <SettingsRow label="Connect from Claude Code">
        {#snippet children(labelId)}
          {@render codeValue(labelId, mcpConnectCommand, "w-80")}
          <Button
            type="button"
            variant="ghost"
            size="sm"
            class="h-8 px-2 text-xs"
            onclick={() => copyToClipboard(mcpConnectCommand)}
          >
            Copy
          </Button>
        {/snippet}
      </SettingsRow>
    </SettingsGroup>
  </div>
{/if}
