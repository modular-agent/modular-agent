{
    // All three saved patches use the same external channels. Run one at a time.
    const patches = new Map((await ma.list_patches()).map(p => [p.name, p]));
    for (const name of ["echo", "map-filter", "script"]) {
        const patch = patches.get(name);
        if (!patch?.running) throw new Error(name + " did not auto-start");
        await patch.stop();
    }

    async function expectOutput(expected) {
        const { value } = await ma.wait_external_output("output");
        if (JSON.stringify(value) !== JSON.stringify(expected)) {
            throw new Error("Expected " + JSON.stringify(expected) + ", got " + JSON.stringify(value));
        }
    }

    async function send(input, expected) {
        await ma.write_channel("input", input);
        await expectOutput(expected);
    }

    async function run(name, check) {
        const patch = patches.get(name);
        await patch.start();
        try {
            await check(patch);
        } finally {
            await patch.stop();
        }
    }

    await run("echo", () => send("hello", "echo: hello"));
    await run("map-filter", () => send([1, 2, 3], [4, 6]));
    await run("script", async () => {
        await send(2, 2);
        await send(3, 5);
    });
    await run("script", async patch => {
        const modules = await patch.get_modules();
        for (const [id, expected] of [["run-sample", 1], ["run-sample", 2], ["reset", 0]]) {
            const button = modules.find(m => m.spec.node_id === id);
            await button.set_configs({ unit: null });
            await expectOutput(expected);
        }
    });
    return { verified: true };
}
