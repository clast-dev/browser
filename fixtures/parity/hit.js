// Records each click in the page's `#hit` line as `hit <count> <ids>`: how
// many clicks arrived, and which marked elements the last one passed
// through, innermost first. The parity test (#920) reads it back through
// the snapshot and requires the count to rise by one per click, so a click
// that dispatched nothing cannot pass on an earlier one's record. Default
// actions are cancelled so links and forms stay put.
let clicks = 0;
document.addEventListener(
	'click',
	(event) => {
		event.preventDefault();
		const ids = event
			.composedPath()
			.map((node) => node.dataset?.id)
			.filter(Boolean);
		clicks += 1;
		document.getElementById('hit').textContent = `hit ${clicks} ${ids.join('>') || 'none'}`;
	},
	true
);
