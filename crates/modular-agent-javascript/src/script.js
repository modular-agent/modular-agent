// One receiver per execution. A saved output function retains only the
// invocation that created it, even when the receiver handles a later input.
export default define => {
    let instance, output;
    return async (value, update, host, method = "process", port = "value") => {
        if (!instance) {
            const Script = define(update);
            instance = new Script();
            Object.defineProperty(instance, "output", { get: () => output });
        }
        output = (port, value) => host("output", { port, value });
        if (method === "process") return instance.process(port, value);
        return instance[method]();
    };
};
