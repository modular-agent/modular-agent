<script lang="ts" module>
</script>

<script lang="ts">
  import { onDestroy, untrack } from "svelte";

  import AlertCircleIcon from "@lucide/svelte/icons/alert-circle";
  import { useSvelteFlow, type NodeProps } from "@xyflow/svelte";
  import { getModuleSpec } from "tauri-plugin-modular-agent-api";
  import type { ModuleSpec } from "tauri-plugin-modular-agent-api";

  import * as Alert from "$lib/components/ui/alert/index.js";
  import { Button } from "$lib/components/ui/button/index.js";
  import * as HoverCard from "$lib/components/ui/hover-card/index.js";
  import { Input } from "$lib/components/ui/input/index.js";
  import { getModuleDefinitions, resolveNodeColor } from "$lib/module";
  import { sharedModuleEvents, sharedModuleStatuses } from "$lib/shared.svelte";

  import { useEditor } from "./context.svelte";
  import { getNodeView } from "./custom-ui/registry";
  import ModuleConfig from "./module-config.svelte";
  import NodeBase from "./node-base.svelte";

  type Props = NodeProps & {
    id: string;
    data: ModuleSpec;
  };

  let { id, data, ...props }: Props = $props();

  // Capture id as a non-reactive value — node id never changes during the component's lifetime.
  // svelte-ignore state_referenced_locally
  const nodeId = id;

  const editor = useEditor();
  const moduleDefs = getModuleDefinitions();
  const moduleDef = $derived(moduleDefs[data?.def_name] ?? null);
  // const description = $derived(moduleDef.description);

  const configError = $derived(editor.configErrors[nodeId]);
  let errorMessages = $state<string[]>([]);
  let inputMessage = $state<string>("");
  let inputCount = $state(0);

  const moduleEvent = sharedModuleEvents.getModule(nodeId);

  // Config update — $effect.pre for synchronous-like timing (before DOM update)
  // untrack the read/write of `data` to avoid cycle: read data → updateNodeData → data changes → re-trigger
  $effect.pre(() => {
    const { key, value, seq } = moduleEvent.configUpdated;
    if (!seq) return;
    untrack(() => {
      let currentValue = data.configs?.[key];
      if (currentValue === value) return;
      // Snapshot: `value` read from the deeply-reactive modules store is a $state
      // proxy for objects/arrays. Nodes are $state.raw, and a proxy stored there
      // makes SvelteFlow's structuredClone (toObject/Handle) throw DataCloneError.
      const newConfigs = { ...data.configs, [key]: $state.snapshot(value) };
      updateNodeData(id, { ...data, configs: newConfigs });
    });
  });

  // Error messages
  // untrack to avoid cycle: .push() reads array → mutates → re-trigger
  $effect(() => {
    const { message, seq } = moduleEvent.error;
    if (!seq) return;
    untrack(() => errorMessages.push(message));
  });

  // Input messages
  // untrack to avoid cycle: inputCount += 1 reads then writes → re-trigger
  $effect(() => {
    const { port, seq } = moduleEvent.input;
    if (!seq) return;
    untrack(() => {
      inputMessage = port;
      inputCount += 1;
    });
  });

  // Spec updated — refetch module spec from backend
  $effect(() => {
    const seq = moduleEvent.specUpdated;
    if (!seq) return;
    getModuleSpec(id).then((spec) => {
      if (spec) {
        updateNodeData(id, { ...spec });
        // The update may have changed port_colors; recolor outgoing edges
        editor.refreshEdgeColorsForNode(id, spec.port_colors ?? null);
      }
    });
  });

  onDestroy(() => sharedModuleEvents.removeModule(nodeId));

  const { updateNodeData } = useSvelteFlow();

  async function updateConfig(key: string, value: any) {
    const oldValue = data.configs?.[key];
    await editor.updateNodeConfig(id, key, oldValue, value);
  }

  function clearError() {
    errorMessages = [];
  }

  // Custom NodeView registered for this module type (replaces the default
  // config iteration in the contents area when present).
  const NodeView = $derived(getNodeView(data.def_name));

  let hide_title = $derived(moduleDef?.hide_title ?? false);
  // Unknown definitions render their def_name as the title; the module path
  // makes it too long for the node, so show the struct name only and keep
  // the full path in the hover tooltip.
  let shortDefName = $derived(data.def_name.split("::").pop() ?? data.def_name);
  let editTitle = $state(false);
  let titleColor = $derived(resolveNodeColor(data, moduleDef));
  let titleColorStyle = $derived(`color: ${titleColor}`);

  const status = $derived(sharedModuleStatuses[nodeId]);
  // The patch is playing but this module's loop is not: its start() failed,
  // or a later stop_module left it in Init. An unknown status (not pulled
  // yet) is neutral.
  const halted = $derived(
    editor.running && !!moduleDef && !data.disabled && status !== undefined && status !== "start",
  );
</script>

{#snippet title()}
  {#if hide_title}
    <div class="flex-none mt-1">
      <div class="flex flex-col flex-nowrap items-start"></div>
    </div>
  {:else}
    <div class="flex-none mt-1">
      <div class="flex flex-col flex-nowrap items-center">
        {#if moduleDef}
          <div class="flex flex-row space-x-2">
            {#if editTitle}
              <Input
                class="nodrag text-left"
                type="text"
                value={data.title ?? moduleDef.title ?? data.def_name}
                autofocus
                onblur={() => (editTitle = false)}
                onkeydown={(evt) => {
                  if (evt.key === "Enter") {
                    const newTitle = evt.currentTarget.value;
                    const oldTitle = data.title ?? null;
                    if (newTitle === "" || newTitle === (moduleDef.title ?? data.def_name)) {
                      if (oldTitle !== null)
                        editor.updateNodeExtension(id, "title", oldTitle, null);
                    } else if (newTitle !== oldTitle) {
                      editor.updateNodeExtension(id, "title", oldTitle, newTitle);
                    }
                    editTitle = false;
                  }
                }}
              />
            {:else}
              <button
                type="button"
                ondblclick={() => (editTitle = true)}
                class="flex-none"
                tabindex={-1}
              >
                <div class="text-xl font-semibold" style={titleColorStyle}>
                  {data.title ?? moduleDef.title ?? data.def_name}
                </div>
              </button>
              {#if configError || errorMessages.length > 0}
                <HoverCard.Root>
                  <HoverCard.Trigger class="ml-4" aria-label={configError ?? "Runtime errors"}>
                    <AlertCircleIcon color="red" />
                  </HoverCard.Trigger>
                  <HoverCard.Content class="w-full max-w-xl">
                    <div class="flex flex-col gap-2 mb-2">
                      {#if configError}
                        <Alert.Root variant="destructive">
                          <Alert.Title>Configuration error</Alert.Title>
                          <Alert.Description>{configError}</Alert.Description>
                        </Alert.Root>
                      {/if}
                      {#each errorMessages as msg}
                        <Alert.Root variant="destructive">
                          <Alert.Description>
                            <div>{msg}</div>
                          </Alert.Description>
                        </Alert.Root>
                      {/each}
                    </div>
                    {#if errorMessages.length > 0}
                      <Button onclick={clearError} variant="outline">Clear runtime errors</Button>
                    {/if}
                  </HoverCard.Content>
                </HoverCard.Root>
              {/if}
            {/if}
          </div>
        {:else}
          <h3 class="text-xl" title={data.def_name}>
            <s>{data.title ?? shortDefName}</s>
          </h3>
        {/if}
      </div>
    </div>
  {/if}
{/snippet}

{#snippet contents()}
  {#if NodeView}
    <NodeView
      nodeId={id}
      defName={data.def_name}
      configs={data.configs ?? {}}
      configSpecs={data.config_specs ?? {}}
      {updateConfig}
      {moduleEvent}
      running={editor.running}
    />
  {:else if data.configs}
    <form class="grow flex flex-col gap-1 pl-7 pr-7 pb-4">
      {#each Object.entries(data.configs) as [key, value] (key)}
        <ModuleConfig name={key} {value} configSpec={data.config_specs?.[key]} {updateConfig} />
      {/each}
    </form>
  {/if}
{/snippet}

<NodeBase
  {id}
  {data}
  {moduleDef}
  {inputCount}
  {halted}
  portColors={data.port_colors}
  {title}
  {contents}
  {...props}
/>
