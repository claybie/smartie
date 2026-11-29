# smartie

`smartie` is a re-write of the [smart-live-rebuild](https://github.com/gentoo/smart-live-rebuild) project in rust. As such, it functions as an `emerge` wrapper that checks live (9999 and 99999999) packages in `@world` for upstream code changes and invokes `emerge` to rebuild those packages if there has been a new commit. It uses a small embedded Python helper to query Portage.

`smartie` supports the Git (`git-r3`, `git-2`, `git`), Mercurial,
Subversion, Bazaar, CVS and Darcs eclasses that are supported by smart-live-rebuild. However, smartie also checks if ebuilds that use the `git`/`git-r*` eclass are being inherited for helper variables without
actually providing Git checkout metadata, and will ignore those packages.

The rebuild runs `emerge --ask --oneshot --verbose` and uses `--ignore-default-opts` so options such as `--update`
or `--noreplace` in `EMERGE_DEFAULT_OPTS` cannot suppress the rebuild. Other
default emerge options are therefore not applied to that separate invocation.

## Build and use

As smartie is Gentoo-specific, there should be no reason for most users to build it outside of adding the `claybie` overlay and emerging it:
```
eselect repository enable claybie
emaint sync -r claybie
emerge app-portage/smartie
```

It is simply invoked with `smartie`.

For testing on other distros/personal curiosity/etc., clone the repo and build with cargo:

```
git clone https://github.com/claybie/smartie.git
cd smartie
cargo build --release
```


