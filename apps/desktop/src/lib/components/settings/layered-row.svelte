<script lang="ts" generics="T">
  import type { Snippet } from "svelte";

  import { Button } from "$lib/components/ui/button/index.js";
  import {
    originOf,
    overriddenBy,
    SOURCE_LABELS,
    valueSeenFrom,
    type LayeredValue,
  } from "$lib/layered-settings";

  import SettingsRow from "./settings-row.svelte";
  import { settingsDialog } from "./state.svelte";

  interface Props {
    label: string;
    description?: string | null;
    value: LayeredValue<T>;
    /** Removes the setting from the source being edited. */
    onreset: () => void;
    /**
     * The control. Receives the label's id, the value to show for the source
     * being edited, and whether the command line fixes the value.
     */
    children: Snippet<[string, T, boolean]>;
  }

  const { label, description, value, onreset, children: control }: Props = $props();

  const target = $derived(settingsDialog.target);
  const origin = $derived(originOf(value));
  const locked = $derived(value.command_line !== undefined);
  const hiddenBy = $derived(locked ? null : overriddenBy(value, target));
</script>

<SettingsRow {label} {description}>
  {#snippet badge()}
    {#if hiddenBy}
      <span class="text-xs text-amber-600 dark:text-amber-400">
        Overridden by {SOURCE_LABELS[hiddenBy].toLowerCase()}
      </span>
    {:else if origin !== "default" && settingsDialog.sources.length > 1}
      <!-- With a single source there is nothing to tell apart. -->
      <span
        class="rounded bg-background px-1.5 py-0.5 text-xs text-muted-foreground"
        title="Where the value in effect is set"
      >
        {SOURCE_LABELS[origin]}
      </span>
    {/if}
  {/snippet}
  {#snippet children(labelId)}
    {@render control(labelId, valueSeenFrom(value, target), locked)}
    {#if !locked && value[target] !== undefined}
      <Button
        type="button"
        variant="ghost"
        size="sm"
        class="h-8 px-2 text-xs"
        title={`Remove from ${SOURCE_LABELS[target].toLowerCase()} settings`}
        onclick={onreset}
      >
        Reset
      </Button>
    {/if}
  {/snippet}
</SettingsRow>
