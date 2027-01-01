{
    const patch = await ma.create_patch(x.name);
    // Use the assigned patch ID to keep global channels unique across runs.
    const send = patch.id + "-in";
    const receive = patch.id + "-out";
    const prefix = "modular_agent_core::channel_module::";
    const input = await patch.add_module(prefix + "ExternalChannelInModule", { name: send });
    const output = await patch.add_module(prefix + "ExternalChannelOutModule", { name: receive }, { x: 240 });
    await patch.connect(input, "value", output, "value");

    await patch.start();
    try {
        for (const value of ["hello", "again"]) {
            await ma.write_channel(send, value);
            const record = await ma.wait_external_output(receive);
            if (record.value !== value) throw new Error("Unexpected echo");
        }
        return { patch_id: patch.id, verified: true };
    } finally {
        await patch.stop();
    }
}
