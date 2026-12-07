<script lang="ts">
  import { useConnection } from "@xyflow/svelte";

  import { useEditor } from "$lib/components/patch-editor/context.svelte";

  import { controlPoint, outward } from "./bezier-utils";

  const connection = useConnection();
  const editor = useEditor();

  const kindOf = (type: "source" | "target") => (type === "source" ? "output" : "input");

  // As in custom-bezier-edge: the line ends at the ring of a port that has
  // one. The far end is at a port only while the pointer is over one.
  let path = $derived.by(() => {
    const c = connection.current;
    if (!c.inProgress) return "";
    const fromOutset = editor.portRingOutset(
      c.fromNode.id,
      kindOf(c.fromHandle.type),
      c.fromHandle.id,
    );
    const toOutset =
      c.toNode && c.toHandle
        ? editor.portRingOutset(c.toNode.id, kindOf(c.toHandle.type), c.toHandle.id)
        : 0;
    const [fx, fy] = outward(c.fromPosition, c.from.x, c.from.y, fromOutset);
    const [tx, ty] = outward(c.toPosition, c.to.x, c.to.y, toOutset);
    const [scx, scy] = controlPoint(c.fromPosition, fx, fy, tx, ty);
    const [tcx, tcy] = controlPoint(c.toPosition, tx, ty, fx, fy);
    return `M${fx},${fy} C${scx},${scy} ${tcx},${tcy} ${tx},${ty}`;
  });

  // By the port the drag started from: the other end is not known yet.
  const instanceSide = $derived.by(() => {
    const c = connection.current;
    if (!c.inProgress) return false;
    return editor.isInstancePort(c.fromNode.id, kindOf(c.fromHandle.type), c.fromHandle.id);
  });
</script>

<path
  d={path}
  fill="none"
  class={["svelte-flow__connection-path", instanceSide && "instance-side"]}
/>
