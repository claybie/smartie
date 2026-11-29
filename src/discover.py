import json
import os
import re
import shlex
import sys

import portage
import portage.data

VARS = (
    "EGIT_VERSION EGIT_REPO_URI EGIT_BRANCH EGIT_COMMIT EGIT_COMMIT_DATE "
    "EHG_REPO_URI EHG_REVISION EHG_CONFIG HG_REV_ID "
    "ESVN_REPO_URI ESVN_STORE_DIR ESVN_WC_REVISION ESVN_REVISION ESVN_USER ESVN_PASSWORD ESVN_OPTIONS "
    "EBZR_REPO_URI EBZR_REVNO EBZR_REVNO_CMD EBZR_REVISION "
    "ECVS_AUTH ECVS_CVS_COMMAND ECVS_MODULE ECVS_SERVER ECVS_TOP_DIR ECVS_USER "
    "ECVS_BRANCH ECVS_CLEAN ECVS_DATE ECVS_LOCAL ECVS_LOCALNAME ECVS_PASS ECVS_RUNAS ECVS_UP_OPTS ECVS_VERSION "
    "ECVS_PROXY ECVS_PROXY_PORT ECVS_SSH_HOST_KEY ECVS_SSH_EXTRA_OPTS "
    "EDARCS_REPOSITORY EDARCS_UPDATE_CMD EDARCS_LOCALREPO EDARCS_TOP_DIR "
    "EDARCS_OPTIONS EDARCS_DARCS_CMD EDARCS_PATCHCOUNT"
).split()
VCS = {"git-r3", "git-2", "git", "mercurial", "subversion", "bzr", "cvs", "darcs"}


def git_override_name(uri):
    repo = re.sub(r"^.*?://[^/]*/", "", uri).removesuffix("/")
    for prefix in ("browse/", "cgit/", "git/", "gitroot/", "p/", "pub/scm/"):
        if repo.startswith(prefix):
            repo = repo[len(prefix):]
            break
    repo = repo.removesuffix(".git").replace("/", "_")
    return re.sub(r"[^a-zA-Z0-9_]", "_", repo).upper()


def normalize_git_uris(env):
    uri = env.get("EGIT_REPO_URI", "")
    if not uri.startswith("("):
        return
    if not uri.endswith(")"):
        raise ValueError("invalid Git repository URI array")
    values = []
    for token in shlex.split(uri[1:-1]):
        match = re.fullmatch(r"\[[0-9]+\]=(.+)", token)
        if not match or any(c.isspace() for c in match.group(1)):
            raise ValueError("unsupported Git repository URI array")
        values.append(match.group(1))
    env["EGIT_REPO_URI"] = " ".join(values)


def apply_git_overrides(cpv, env, config):
    pn = portage.cpv_getkey(cpv).split("/", 1)[1].replace("-", "_").replace("+", "_")
    if pn[0].isdigit():
        pn = "_" + pn
    for short, key in (("REPO", "EGIT_REPO_URI"), ("BRANCH", "EGIT_BRANCH"),
                       ("COMMIT", "EGIT_COMMIT"), ("COMMIT_DATE", "EGIT_COMMIT_DATE")):
        value = config.get(f"{pn}_LIVE_{short}")
        if value is not None:
            env[key] = value
    uris = env.get("EGIT_REPO_URI", "").split()
    if not uris:
        return
    name = git_override_name(uris[0])
    for short, key in (("REPO", "EGIT_REPO_URI"), ("BRANCH", "EGIT_BRANCH"),
                       ("COMMIT", "EGIT_COMMIT"), ("COMMIT_DATE", "EGIT_COMMIT_DATE")):
        value = config.get(f"EGIT_OVERRIDE_{short}_{name}")
        if value:
            env[key] = value


def main():
    root = portage.settings["EROOT"]
    db = portage.db[root]["vartree"].dbapi
    portdb = portage.db[root]["porttree"].dbapi
    result = {
        "packages": [],
        "errors": [],
        "default_options": shlex.split(portage.settings.get("EMERGE_DEFAULT_OPTS", "")),
        "userpriv": None,
    }
    if os.geteuid() == 0 and "userpriv" in portage.settings.features:
        result["userpriv"] = [int(portage.data.portage_uid), int(portage.data.portage_gid)]
    for cpv in db.cpv_all():
        package = None
        try:
            inherited, slot, repository, properties = db.aux_get(
                cpv, ["INHERITED", "SLOT", "repository", "PROPERTIES"]
            )
            vcs = VCS.intersection(inherited.split())
            if not vcs:
                continue
            # git-2 and git can inherit git-r3; each represents one checkout.
            if "git-r3" in vcs:
                vcs -= {"git-2", "git"}
            elif "git-2" in vcs:
                vcs.discard("git")
            package = {
                "cpv": str(cpv),
                "cp": portage.cpv_getkey(cpv),
                "version_atom": "~" + str(cpv).removesuffix(
                    "-" + portage.versions.catpkgsplit(cpv)[3]
                ),
                "slot": slot.split("/", 1)[0],
                "repository": repository,
                "vcs": sorted(vcs),
                "env": {},
                "error": "",
                "rebuild_error": "",
            }
            result["packages"].append(package)
            try:
                atom = f'{package["cp"]}:{package["slot"]}'
                if not portdb.match(atom):
                    package["rebuild_error"] = f"no visible ebuild satisfies {atom}"
            except Exception as exc:
                package["rebuild_error"] = f"cannot check available ebuilds: {exc}"
            env_path = db.getpath(cpv, filename="environment.bz2")
            if not os.path.isfile(env_path):
                package["error"] = "installed environment is missing"
                continue
            package["env"] = db._aux_env_search(cpv, VARS)
            if not all(key in package["env"] for key in ("EGIT_REPO_URI", "EGIT_VERSION")):
                vcs -= {"git-r3", "git-2", "git"}
                package["vcs"] = sorted(vcs)
                if not vcs:
                    result["packages"].pop()
                    continue
            if "live" not in properties.split() and not any(
                package["env"].get(key)
                for key in ("EGIT_VERSION", "HG_REV_ID", "ESVN_WC_REVISION",
                            "EBZR_REVNO", "ECVS_VERSION", "EDARCS_PATCHCOUNT")
            ):
                result["packages"].pop()
                continue
            config = portage.config(clone=portage.settings)
            config.setcpv(cpv, mydb=db)
            if vcs.intersection({"git-r3", "git-2", "git"}):
                normalize_git_uris(package["env"])
                apply_git_overrides(cpv, package["env"], config)
            config_keys = {
                "mercurial": ("EHG_REPO_URI", "EHG_REVISION", "EHG_CONFIG"),
                "subversion": ("ESVN_REPO_URI", "ESVN_REVISION", "ESVN_OPTIONS"),
                "bzr": ("EBZR_REPO_URI", "EBZR_REVISION"),
                "cvs": ("ECVS_SERVER", "ECVS_MODULE", "ECVS_BRANCH", "ECVS_DATE"),
                "darcs": ("EDARCS_REPOSITORY",),
            }
            for backend in vcs:
                for key in config_keys.get(backend, ()):
                    current = config.get(key)
                    if current is not None and current != package["env"].get(key, ""):
                        package["error"] = f"current {key} differs from installed metadata"
                        break
        except Exception as exc:
            message = f"{cpv}: cannot read installed metadata: {exc}"
            if package is not None:
                package["error"] = message
            else:
                result["errors"].append(message)
    json.dump(result, sys.stdout)


if __name__ == "__main__":
    main()
