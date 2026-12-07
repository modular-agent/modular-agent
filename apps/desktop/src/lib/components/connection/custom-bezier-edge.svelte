<script lang="ts">
  import { BaseEdge, getBezierEdgeCenter, type EdgeProps } from "@xyflow/svelte";

  import { useEditor } from "$lib/components/patch-editor/context.svelte";
  import { connKey } from "$lib/components/patch-editor/merge";

  import { controlPoint, outward } from "./bezier-utils";

  let {
    id,
    sourceX,
    sourceY,
    sourcePosition,
    targetX,
    targetY,
    targetPosition,
    source,
    sourceHandleId,
    target,
    targetHandleId,
    style,
    interactionWidth,
    label,
    labelStyle,
    markerStart,
    markerEnd,
  }: EdgeProps = $props();

  const editor = useEditor();

  // Joins a per-instance module to a shared one past Enter Instance and Exit
  // Instance: it stays in the patch and delivers nothing.
  const invalid = $derived(
    editor.invalidConnKeys.has(connKey(source, sourceHandleId, target, targetHandleId)),
  );

  // Both ends, so an invalid connection, which has one end on the shared side,
  // keeps the width of a shared one.
  const instanceSide = $derived(
    editor.isInstancePort(source, "output", sourceHandleId) &&
      editor.isInstancePort(target, "input", targetHandleId),
  );

  // The connection ends at the ring of a port that has one, not at the handle
  // inside it.
  const sourceOutset = $derived(editor.portRingOutset(source, "output", sourceHandleId));
  const targetOutset = $derived(editor.portRingOutset(target, "input", targetHandleId));

  let pathData = $derived.by(() => {
    const [sx, sy] = outward(sourcePosition, sourceX, sourceY, sourceOutset);
    const [tx, ty] = outward(targetPosition, targetX, targetY, targetOutset);
    const [scx, scy] = controlPoint(sourcePosition, sx, sy, tx, ty);
    const [tcx, tcy] = controlPoint(targetPosition, tx, ty, sx, sy);
    const path = `M${sx},${sy} C${scx},${scy} ${tcx},${tcy} ${tx},${ty}`;
    const [labelX, labelY] = getBezierEdgeCenter({
      sourceX: sx,
      sourceY: sy,
      targetX: tx,
      targetY: ty,
      sourceControlX: scx,
      sourceControlY: scy,
      targetControlX: tcx,
      targetControlY: tcy,
    });
    return { path, labelX, labelY };
  });
</script>

{#if invalid}
  <path class="invalid-outline" d={pathData.path} />
{/if}
<BaseEdge
  {id}
  path={pathData.path}
  labelX={pathData.labelX}
  labelY={pathData.labelY}
  {label}
  {labelStyle}
  {markerStart}
  {markerEnd}
  interactionWidth={interactionWidth ?? (instanceSide ? 14 : 8)}
  {style}
  class={instanceSide ? "instance-side" : undefined}
/>

<style>
  /* Wider than the 8px wire, so it shows as a red border along both sides. */
  .invalid-outline {
    fill: none;
    stroke: var(--color-destructive);
    stroke-width: 14px;
    stroke-linecap: round;
  }
</style>
