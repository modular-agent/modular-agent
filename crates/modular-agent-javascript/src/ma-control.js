// Control only. Bind every handle to this invocation's expiring host.
// Methods are non-enumerable so a script can return a handle as plain data.
function handle(data, methods) {
    for (const [key, value] of Object.entries(methods)) {
        Object.defineProperty(data, key, { value });
    }
    return Object.freeze(data);
}

export default body => (x, update, host) => {
    const cursors = new Map();

    function moduleHandle(patch_id, spec) {
        const module_id = spec.id ?? spec.module_id;
        return handle({ id: module_id, patch_id, spec }, {
            update: patch => host("update_module_spec", { module_id, patch }),
            set_configs: configs => host("set_module_configs", { module_id, configs }),
            remove: () => host("remove_module", { patch_id, module_id }),
        });
    }

    function patchHandle({ id, name, running }) {
        const patch_id = id;
        const get_spec = () => host("get_patch_spec", { patch_id });
        function connection(operation, source, source_handle, target, target_handle) {
            if (source.patch_id !== id || target.patch_id !== id) {
                throw new TypeError("Both modules must belong to this patch");
            }
            return host(operation, {
                patch_id, source: source.id, source_handle, target: target.id, target_handle,
            });
        }
        return handle({ id, name, running }, {
            get_spec,
            async get_modules() {
                const spec = await get_spec();
                return spec.modules.map(item => moduleHandle(id, item));
            },
            async add_module(def_name, configs = {}, layout = {}) {
                const spec = await host("add_module", { ...layout, patch_id, def_name, configs });
                return moduleHandle(id, spec);
            },
            connect: (...args) => connection("add_connection", ...args),
            disconnect: (...args) => connection("remove_connection", ...args),
            start: () => host("start_patch", { patch_id }),
            stop: () => host("stop_patch", { patch_id }),
            save: (name = null) => host("save_patch", { patch_id, name }),
            get_errors: (options = {}) => host("get_module_errors", { ...options, patch_id }),
        });
    }

    async function list_patches() {
        const { patches } = await host("list_patches", null);
        return patches.map(patchHandle);
    }

    const ma = Object.freeze({
        list_module_definitions: () => host("list_module_definitions", null),
        get_module_definition: def_name => host("get_module_definition", { def_name }),
        list_patches,
        async get_patch(id) {
            const patch = (await list_patches()).find(p => p.id === id);
            if (!patch) throw new Error("Unknown patch ID: " + id);
            return patch;
        },
        async create_patch(name) {
            const { patch_id } = await host("create_patch", { name });
            return patchHandle({ id: patch_id, name, running: false });
        },
        write_channel: (channel, value) => host("write_channel", { channel, value }),
        get_external_outputs: (options = {}) => host("get_external_outputs", options),
        async wait_external_output(channel, { timeout_ms = 3000, since_seq = null } = {}) {
            const record = await host("wait_external_output", {
                channel, timeout_ms, since_seq: since_seq ?? cursors.get(channel) ?? null,
            });
            cursors.set(channel, record.seq);
            return record;
        },
    });
    return body(x, update, ma);
};
