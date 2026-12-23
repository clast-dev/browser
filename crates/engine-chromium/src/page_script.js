async (source, limit, sourceUrl) => {
    const evaluate = eval;
    const stringify = JSON.stringify;
    const toString = String;
    const isError = Error.isError;
    const unavailable = "[exception detail unavailable]";
    // Count UTF-8 bytes using primitive indexing. The page can replace encoders
    // and prototype methods before the wrapper starts.
    const bounded = parts => {
        let text = "";
        let bytes = 0;
        for (let part = 0; part < parts.length; part++) {
            const value = parts[part];
            if (typeof value !== "string") return unavailable;
            for (let i = 0; i < value.length; i++) {
                let char = value[i];
                let size = char < "\u0080" ? 1 : char < "\u0800" ? 2 : 3;
                if (char >= "\ud800" && char <= "\udbff" && i + 1 < value.length) {
                    const next = value[i + 1];
                    if (next >= "\udc00" && next <= "\udfff") {
                        char += next;
                        size = 4;
                        i++;
                    }
                }
                if (bytes + size > 2048) return text;
                text += char;
                bytes += size;
            }
        }
        return text;
    };
    const detail = reason => {
        try {
            if (!isError(reason)) return bounded([toString(reason)]);
            const { name, message } = reason;
            const label = name === undefined ? "Error" : toString(name);
            const body = message === undefined ? "" : toString(message);
            return bounded(label && body ? [label, ": ", body] : [label || body]);
        } catch {
            return unavailable;
        }
    };
    // Test the same string compilation path without running the supplied source.
    try {
        evaluate("");
    } catch {
        return "policy";
    }
    let value;
    try {
        value = evaluate(source + "\n//# sourceURL=" + sourceUrl);
    } catch (reason) {
        return "!" + detail(reason);
    }
    try {
        value = await value;
    } catch (reason) {
        return "?" + detail(reason);
    }
    if (value === undefined) return "undefined";
    try {
        const encoded = stringify(value);
        if (typeof encoded !== "string") return "invalid";
        // A primitive string's length cannot be changed by page code.
        return encoded.length <= limit ? "=" + encoded : "large";
    } catch {
        return "invalid";
    }
}
