<script lang="ts">
  import type { InstanceInfo } from "tauri-plugin-modular-agent-api";

  import { Badge } from "$lib/components/ui/badge/index.js";
  import * as Select from "$lib/components/ui/select/index.js";

  import { useEditor } from "./context.svelte";
  import { instanceKey, type InstanceRef } from "./instances";

  const editor = useEditor();

  const PRIMARY = "";
  const STALE_HINT =
    "The patch has changed since this instance was made. It keeps running the modules and connections it was made with.";

  const selected = $derived(
    editor.selectedInstance ? instanceKey(editor.selectedInstance) : PRIMARY,
  );

  // The frames that have an instance, in the order core lists them. A frame
  // has no name, so it is told from the others by its place here.
  const frames = $derived([...new Set(editor.instances.map((i: InstanceInfo) => i.frame))]);

  // A scoped instance is named by a generated id, which says nothing beyond
  // telling one from another.
  function label({ frame, id }: InstanceRef): string {
    const name = id.lifetime === "scoped" ? `call ${id.value.slice(0, 8)}` : id.value;
    return frames.length > 1 ? `${name} (frame ${frames.indexOf(frame) + 1})` : name;
  }

  function select(key: string) {
    const instance = editor.instances.find((i) => instanceKey(i) === key);
    void editor.selectInstance(instance ?? null);
  }
</script>

{#if editor.instances.length > 0}
  <div class="flex items-center gap-2">
    <Select.Root type="single" value={selected} onValueChange={select}>
      <Select.Trigger size="sm" aria-label="Instance" class="min-w-40 max-w-72 bg-background">
        <span class="truncate">
          {editor.selectedInstance ? label(editor.selectedInstance) : "Primary"}
        </span>
      </Select.Trigger>
      <Select.Content class="max-h-80">
        <Select.Item value={PRIMARY}>Primary</Select.Item>
        {#each editor.instances as instance (instanceKey(instance))}
          <Select.Item value={instanceKey(instance)}>
            <span class="truncate">{label(instance)}</span>
            {#if instance.stale}
              <span class="text-muted-foreground text-xs" title={STALE_HINT}>outdated</span>
            {/if}
          </Select.Item>
        {/each}
      </Select.Content>
    </Select.Root>
    {#if editor.readonly}
      <Badge variant="secondary" title="Only the primary instance can be edited.">Read-only</Badge>
      {#if editor.shownInstance?.stale}
        <Badge variant="outline" class="bg-background" title={STALE_HINT}>Outdated</Badge>
      {/if}
    {/if}
  </div>
{/if}
