# rustpack-store

On-disk store under `$XDG_DATA_HOME/rustpack` (else
`~/.local/share/rustpack`): `runtimes/<toolchain>/runtime.json`
(components + target triples as extensions),
`apps/<id>/versions/<v>/` with a `current -> versions/<v>`
deployment symlink and `metadata.json` (binary sha256), plus
`registry/` and `cache/` scratch. List/info/uninstall/prune.
