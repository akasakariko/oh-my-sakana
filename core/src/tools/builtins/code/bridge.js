// All of this, including both sides of the promise queue, is guest code.
// The Rust host treats the entire queue as untrusted input.
const bridge = (() => {
    let queue = [];
    const pending = new Map();
    let count = 0;
    let result;
    let output = "";
    function request(kind, path) {
        if (typeof path !== "string") throw new TypeError("Expected a project-relative path");
        if (++count > 32) throw new Error("code call limit exceeded");
        const id = count;
        return new Promise((resolve, reject) => {
            pending.set(id, {resolve, reject});
            queue.push({kind, path, id});
        });
    }
    const read = ({path}) => request("read", path);
    const tools = Object.freeze({
        read,
        read_file: read,
        ls: async ({path = "."} = {}) => JSON.parse(await request("ls", path)),
        grep: async ({path, pattern}) => {
            if (typeof pattern !== "string") throw new TypeError("Expected a literal string");
            return (await read({path})).split(/\r?\n/).filter(line => line.includes(pattern));
        },
    });
    function text(value) {
        if (output.length > 16384) return;
        const str = typeof value === "string" ? value : JSON.stringify(value);
        output += (output ? "\n" : "") + String(str).slice(0, 16386);
    }
    return Object.freeze({
        async start(fn) {
            try {
                const value = await fn(tools, text);
                if (value !== undefined) text(value);
                result = {output};
            } catch (error) {
                result = {error: String(error).slice(0, 1024)};
            }
        },
        poll() {
            const calls = queue;
            queue = [];
            return JSON.stringify(result || {calls});
        },
        settle({id, ok, value}) {
            const handler = pending.get(id);
            pending.delete(id);
            if (ok) handler.resolve(value);
            else handler.reject(new Error(value));
        },
    });
})();
