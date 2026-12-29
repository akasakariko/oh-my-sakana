// All of this, including both sides of the promise queue, is guest code.
// The Rust host treats the entire queue as untrusted input.
const bridge = (() => {
    let queue = [];
    const pending = new Map();
    let count = 0;
    let result;
    // Six JSON bytes per UTF-16 code unit is the worst case. This cap
    // includes separators and stays below the host's 128 KiB envelope cap.
    const outputUnits = 16384;
    let output = "";
    let truncated = false;
    function request(kind, path, prefix, offset, limit) {
        if (typeof path !== "string") throw new TypeError("Expected a project-relative path");
        if (++count > 32) throw new Error("code call limit exceeded");
        const id = count;
        return new Promise((resolve, reject) => {
            pending.set(id, {resolve, reject});
            queue.push({kind, path, id, prefix, offset, limit});
        });
    }
    const read = async ({path, offset, limit}) => {
        for (const value of [offset, limit]) {
            if (value !== undefined && (!Number.isSafeInteger(value) || value < 1))
                throw new TypeError("Expected a positive integer range");
        }
        const {value, truncated} = await request("read", path, undefined, offset, limit);
        if (truncated) throw new Error("cannot read a truncated file result");
        return value;
    };
    const tools = Object.freeze({
        read,
        read_file: read,
        ls: async ({path = ".", prefix = ""} = {}) => {
            if (typeof prefix !== "string") throw new TypeError("Expected a literal prefix");
            return JSON.parse((await request("ls", path, prefix)).value);
        },
        grep: async ({path, pattern}) => {
            if (typeof pattern !== "string") throw new TypeError("Expected a literal string");
            const {value, truncated} = await request("read", path);
            if (truncated) throw new Error("cannot grep a truncated file result");
            const lines = value.split(/\r?\n/);
            // A terminal newline ends the last line, but does not add another.
            if (lines.at(-1) === "") lines.pop();
            return lines.filter(line => line.includes(pattern));
        },
    });
    function clip(str, budget) {
        let end = Math.min(str.length, budget);
        if (end < str.length && str.charCodeAt(end - 1) >= 0xd800 &&
            str.charCodeAt(end - 1) <= 0xdbff) end--;
        return str.slice(0, end).toWellFormed();
    }
    function text(value) {
        if (truncated) return;
        const str = typeof value === "string" ? value : String(JSON.stringify(value));
        const separator = output ? "\n" : "";
        const budget = outputUnits - output.length - separator.length;
        if (budget < 0) {
            truncated = true;
            return;
        }
        const clipped = clip(str, budget);
        truncated = clipped.length < str.length;
        output += separator + clipped;
    }
    return Object.freeze({
        async start(fn, editing, raw) {
            try {
                const state = raw ? JSON.parse(raw) : undefined;
                const value = state === undefined ? await fn(tools, text) : await fn(tools, text, state);
                if (editing) {
                    if (typeof value?.path !== "string" || typeof value?.content !== "string")
                        throw new TypeError("code_edit must return {path,content}");
                    result = {write: value};
                    return;
                }
                if (value !== undefined) text(value);
                if (state === undefined) {
                    result = {output, truncated};
                } else {
                    // The host separately validates object shape, JSON and byte limits.
                    const state_json = JSON.stringify(state, (_key, v) => {
                        if (["function", "symbol", "undefined", "bigint"].includes(typeof v) ||
                            (typeof v === "number" && !Number.isFinite(v)))
                            throw new TypeError("code state requires JSON values");
                        return v;
                    });
                    if (state_json.length > 8192) throw new Error("code state exceeds 8 KiB");
                    result = {output, truncated, state_json};
                }
            } catch (error) {
                result = {error: clip(String(error), 1024)};
            }
        },
        poll() {
            const calls = queue;
            queue = [];
            return JSON.stringify(result || {calls});
        },
        settle({id, ok, value, truncated}) {
            const handler = pending.get(id);
            pending.delete(id);
            if (ok) handler.resolve({value, truncated});
            else handler.reject(new Error(value));
        },
        settleJson(raw) {
            const {id, ok, value, truncated} = JSON.parse(raw);
            const handler = pending.get(id);
            pending.delete(id);
            if (ok) handler.resolve({value, truncated});
            else handler.reject(new Error(value));
        },
    });
})();
