# Packaging the Linux CLI for npm

The package includes the x86-64 Linux command, MCP server, service and license
notices. It uses the same native binary as the [Linux installer](releases.md#bash-on-linux).
Use a writable npm prefix. The launcher restores the executable's build time
after npm extracts it, so the service can tell which build is newer.

## Test a release

Use Bash at the repository root on x86-64 Linux with npm and the
[Linux prerequisites](releases.md#linux-prerequisites). Copy an exact tag
from [Releases](https://github.com/clast-dev/browser/releases), including
the leading `v`. The public packer requires a tag and checks the archive
checksum and CLI version. The usual `--npm-pack` package stays private.

```bash
read -rp 'Release tag: ' tag
out=$(mktemp -d)
installer="$PWD/scripts/install.sh"
(cd "$out" && bash "$installer" "$tag" --npm-public-pack)
packages=("$out"/clast-browser-*.tgz)
package=${packages[0]}
npm publish --dry-run --json --access public --tag nightly --registry=https://registry.npmjs.org/ "$package"
npx --offline --yes --ignore-scripts --package="$package" clast-browser --version
npm install --global --offline --ignore-scripts --prefix "$out/test" "$package"
"$out/test/bin/clast-browser" --version
```

Check that both versions match the release. A nightly commit gets a leading
`g` in the npm version so a numeric hash starting with zero stays valid.
The native command still prints the original build ID.

## Publish an approved nightly

Publishing is a separate maintainer action. Check the registry, account,
tarball contents and tag before publishing. Use the same tarball you tested.
Versions on npm cannot be reused.

```bash
registry=https://registry.npmjs.org/
npm whoami --registry="$registry"
npm publish --access public --tag nightly --registry="$registry" "$package"
npm view --registry="$registry" clast-browser@nightly version dist.integrity
```

Compare the registry integrity to the dry run. Test
`npx --yes clast-browser@nightly --version` from outside the checkout.
The unqualified commands `npx clast-browser` and
`npm install --global clast-browser` use the `latest` tag. To promote
a preview with explicit approval, copy the exact npm version you verified.

```bash
read -rp 'Verified npm version: ' version
npm dist-tag add "clast-browser@$version" latest --registry="$registry"
npx --yes clast-browser --version
```

Keep a record of the previous tag values. To roll back, move the affected
tag to its previous verified version with `npm dist-tag add`. Installed
copies keep their current build until the user reinstalls or upgrades.
