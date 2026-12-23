async (source, limit, sourceUrl) => {
    let stringify;
    let value;
    try {
        stringify = JSON.stringify;
        value = (0, eval)(source + "\n//# sourceURL=" + sourceUrl);
    } catch {
        return "threw";
    }
    try {
        value = await value;
    } catch {
        return "rejected";
    }
    try {
        const encoded = stringify(value);
        if (typeof encoded !== "string") return "invalid";
        // A primitive string's length cannot be changed by page code.
        return encoded.length <= limit ? "=" + encoded : "large";
    } catch {
        return "invalid";
    }
}
