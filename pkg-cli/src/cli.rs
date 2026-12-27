//! pkg-cli/src/cli.rs — clap-4 derive definitions for the full `pkg`
//! subcommand surface (SPEC "pkg-cli"; v11 §16.1; Issue 1 §5 `--opt`;
//! Issue 4.4 `--dry-run`/`--skip-rebuilds`/`--background`; Issue 5 §5.3
//! `undo`).

use clap::{Args, Parser, Subcommand};

#[derive(Debug, Parser)]
#[command(name = "pkg", version, about = "Source-first package manager")]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Clone, Copy, Default, Args)]
pub struct OutputFlags {
    /// Suppress routine build progress as well as compiler output
    #[arg(long, conflicts_with = "verbose")]
    pub quiet: bool,

    /// Stream all compiler output with per-package progress prefixes
    #[arg(long, conflicts_with = "quiet")]
    pub verbose: bool,
}

/// Flags shared by every transaction that can trigger builds/cascades
/// (install, upgrade; `build` takes the build-relevant subset).
#[derive(Debug, Clone, Args)]
pub struct TransactionFlags {
    #[command(flatten)]
    pub output: OutputFlags,

    /// Declared-option override for this transaction, `name=0|1`
    /// (Issue 1 §5: per-command precedence; not persisted). Repeatable.
    #[arg(long = "opt", value_name = "name=val")]
    pub opts: Vec<String>,

    /// Resolve packages from an unsigned local recipe tree before the
    /// installed checkout. Accepts ports, flat, or generated-repo layout.
    #[arg(long, value_name = "DIR")]
    pub recipe_tree: Option<std::path::PathBuf>,

    /// Resolve and preview the full cascade, then stop (Issue 4.4.1).
    #[arg(long)]
    pub dry_run: bool,

    /// Activate direct updates and DEFER the rebuild cascade
    /// (Issue 4.4.2). Refuses to defer security-relevant cascades
    /// without --defer-security.
    #[arg(long)]
    pub skip_rebuilds: bool,

    /// Permit --skip-rebuilds to defer a cascade containing a security
    /// fix. Deliberately un-ergonomic (Issue 4.4.2): the value must be
    /// typed out in full.
    #[arg(long, value_name = "I-understand")]
    pub defer_security: Option<String>,

    /// Detach the build phase to the pkg-buildd supervisor
    /// (Issue 4.2.3); the resolver and cascade plan commit up front.
    #[arg(long)]
    pub background: bool,

    /// Skip the critical-set double build (§10.5.6 opt-out; the double
    /// build is the default because that is the safe direction).
    #[arg(long)]
    pub no_repro_check: bool,

    /// Total compile jobs Yakimo may run at once (scheduler token pool;
    /// Issue 4.2.1). Overrides `[build] jobs` in config.toml; default
    /// is the machine's core count.
    #[arg(long, value_name = "N")]
    pub jobs: Option<u32>,

    /// Assume yes to interactive confirmations (§16.3).
    #[arg(short = 'y', long)]
    pub assume_yes: bool,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Install a package (binary-first n/a — source builds only; §16.1).
    Install {
        /// `name`, `name@version`, `name=version`, a local recipe directory,
        /// or its pkg-meta.toml file.
        specs: Vec<String>,
        #[command(flatten)]
        flags: TransactionFlags,
    },

    /// Remove a package (§16.6 reverse-dependency protection).
    Remove {
        name: String,
        /// Also remove reverse dependents (shows the full set first).
        #[arg(long)]
        recursive: bool,
        /// Remove only the named package, ignoring dependents.
        #[arg(long)]
        force: bool,
        #[arg(short = 'y', long)]
        assume_yes: bool,
    },

    /// Upgrade all or named packages.
    Upgrade {
        specs: Vec<String>,
        /// Upgrade everything installed (default when no names given).
        #[arg(long)]
        all: bool,
        #[command(flatten)]
        flags: TransactionFlags,
    },

    /// Fetch and verify the latest repository index (§10.6). Writer for
    /// lock purposes (§9.4).
    Sync {
        /// Bypass the local cache TTL, fetch immediately.
        #[arg(long)]
        force: bool,
        /// Show cache age, last successful sync, and freshness; no
        /// network access.
        #[arg(long)]
        status: bool,
    },

    /// Search the repository index.
    Search { query: String },

    /// Show installed version, ABI/option tags, deps, files (§16.1);
    /// option deltas from recipe default (Issue 1 §5).
    Info { name: String },

    /// Explain why a package is installed (dependency chain).
    Why { name: String },

    /// Show the PubGrub explanation for an unsatisfiable constraint.
    Explain { constraint: String },

    /// Pin a package to a version or ABI track (§5.6.1). No version:
    /// show the current pin.
    Pin {
        package: String,
        version: Option<String>,
        #[arg(long, value_name = "exact|abi-track")]
        mode: Option<String>,
    },

    /// Remove a pin.
    Unpin { package: String },

    /// Preferred providers for virtual packages (§16.1).
    Alternatives {
        #[command(subcommand)]
        action: AlternativesAction,
    },

    /// Repository-curated resolution profiles (§10.3).
    Profile {
        #[command(subcommand)]
        action: ProfileAction,
    },

    /// Rebuild packages whose dependencies changed due to provider
    /// switching (§16.1).
    Rebuild {
        /// Rebuild packages whose virtual dependencies now resolve to a
        /// different (not yet installed) preferred provider.
        #[arg(long)]
        affected: bool,
        #[arg(short = 'y', long)]
        assume_yes: bool,
        #[command(flatten)]
        output: OutputFlags,
    },

    /// Run scanner diagnostics (§8.6).
    Check {
        /// Package name or binary path ($PATH search for names).
        target: Option<String>,
        #[arg(long)]
        verbose: bool,
        #[arg(long, value_name = "minimal|standard|deep")]
        depth: Option<String>,
        #[arg(long)]
        nss: bool,
        #[arg(long)]
        suggest: bool,
    },

    /// Show build options — Yakimo's "USE flags" (§4.3). Without a
    /// name: the standing configuration from options.toml (+ includes),
    /// with the file each value came from. With a name: every option
    /// the package's recipe declares — default, description, your
    /// configured value, and the effective value a build would use.
    Options { name: Option<String> },

    /// Remove dependency-only packages no longer required (§16.6).
    Autoremove {
        #[arg(short = 'y', long)]
        assume_yes: bool,
    },

    /// Prune unreferenced store dirs / reclaim the artifact cache.
    Clean {
        /// Also prune dirs referenced only by old generations
        /// (Issue 5 §5.2: warns which generations become non-restorable).
        #[arg(long)]
        garbage: bool,
        /// Reclaim the personal artifact cache (Issue 4.5).
        #[arg(long)]
        cache: bool,
    },

    /// List transactions, or show one generation's package-set diff.
    History {
        /// Generation id; omit to list all.
        generation: Option<i64>,
        #[arg(long)]
        json: bool,
    },

    /// Restore the pre-transaction state of transaction N (default:
    /// the most recent restorable). STRICTLY SEQUENTIAL (Issue 5 §5.3).
    Undo {
        /// Transaction (generation) to undo.
        n: Option<i64>,
        /// NOT SUPPORTED — reserved so the refusal is discoverable
        /// (Issue 5 §5.4). Use `pkg install <pkg>=<old-version>` +
        /// `pkg pin` for single-package downgrades.
        #[arg(long, value_name = "name")]
        package: Option<String>,
        /// Rebuild pruned store dirs from their pinned recipe commits
        /// instead of failing (Issue 5 §5.5.5 — clearly-labeled
        /// fallback; converts instant undo into a source-build session).
        #[arg(long)]
        rebuild_missing: bool,
        #[arg(short = 'y', long)]
        assume_yes: bool,
    },

    /// Named, exportable environments (Issue 2 §4).
    Env {
        #[command(subcommand)]
        action: EnvAction,
    },

    /// Print the generated build-time environment (v11 §16.1's
    /// original `pkg env`, renamed per Issue 2 §4's note).
    BuildEnv {
        name: String,
        /// Resolve a hypothetical version instead of the installed one.
        #[arg(long)]
        resolve: bool,
    },

    /// Security advisories, deleted-inode processes, supply-chain
    /// provenance (v11 §16.1, v13 §7, Issue 3.6).
    Audit {
        #[arg(long)]
        json: bool,
        /// List PIDs/services holding deleted glibc inodes (v13 §7).
        #[arg(long)]
        glibc: bool,
        /// Supply-chain report: attestations, provenance, repro (Issue 3.6).
        #[arg(long)]
        supply_chain: bool,
        /// Restrict --supply-chain to the critical set.
        #[arg(long)]
        critical: bool,
        /// Acknowledge a --supply-chain hard finding for a package
        /// (unblocks install/upgrade in enforcement mode, Issue 3.6).
        #[arg(long, value_name = "package")]
        acknowledge: Option<String>,
        /// Environment staleness scope (§16.1): audit the resolved
        /// identities locked into a named environment instead of the
        /// installed set.
        #[arg(long, value_name = "name")]
        env: Option<String>,
    },

    /// Run a binary in a temporary mount namespace (§16.1).
    Isolate {
        path: String,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },

    /// Fetch + verify sources for a package name, recipe directory, or manifest file.
    Fetch { name: String },

    /// Force a source build from a package name, recipe directory, or manifest file.
    Build {
        name: String,
        #[arg(long = "opt", value_name = "name=val")]
        opts: Vec<String>,
        /// Total compile jobs for this build (see `--jobs` on install).
        #[arg(long, value_name = "N")]
        jobs: Option<u32>,
        /// Bypass the personal artifact cache (Issue 4.5: "exists for
        /// paranoia").
        #[arg(long)]
        no_cache: bool,
        #[command(flatten)]
        output: OutputFlags,
    },

    /// Enter a retained, isolated build workspace for recipe development.
    DebugShell {
        /// Package name, local recipe directory, or pkg-meta.toml file.
        name: String,
        #[arg(long = "opt", value_name = "name=val")]
        opts: Vec<String>,
        #[arg(long, value_name = "N")]
        jobs: Option<u32>,
        /// Run prerequisites and enter before prepare, compile, check, or install.
        #[arg(long, value_name = "PHASE")]
        phase: Option<String>,
        /// Resume without wiping or fetching the retained workspace.
        #[arg(long)]
        resume: bool,
        /// Permanently remove this package's debug workspace.
        #[arg(long)]
        remove_tree: bool,
        /// Export unified source and recipe diffs to this directory.
        #[arg(long, value_name = "DIR")]
        export: Option<std::path::PathBuf>,
    },

    /// Trust-chain management (§10.5.4).
    Key {
        #[command(subcommand)]
        action: KeyAction,
    },

    /// Database maintenance (§9.3).
    Db {
        #[command(subcommand)]
        action: DbAction,
    },

    /// Inspect or retry failed post-activation maintenance operations.
    Hooks {
        #[command(subcommand)]
        action: HooksAction,
    },

    #[command(about = "Manage declarative imported /etc configuration")]
    Config {
        #[command(subcommand)]
        action: ConfigAction,
    },

    /// First-boot bootstrap checks (v13 §9 exposes --verify-layout).
    Bootstrap {
        /// Re-verify the glibc anchor/stage same-filesystem invariant.
        #[arg(long)]
        verify_layout: bool,
    },

    /// Restart services holding deleted inodes, in OpenRC dependency
    /// order (v13 §7).
    ApplyPendingRestarts {
        #[arg(short = 'y', long)]
        assume_yes: bool,
    },

    /// Inspect or schedule deferred rebuild cascades (Issue 4.3.3).
    Cascade {
        /// Schedule the pending cascade (e.g. `--at 03:00`).
        #[arg(long, value_name = "HH:MM")]
        at: Option<String>,
        /// Run the pending cascade now (what the nightly timer calls).
        #[arg(long)]
        execute_pending: bool,
        /// Override the idle-window power/idle guards (Issue 4.3.3).
        #[arg(long)]
        ignore_power: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum AlternativesAction {
    /// List virtual packages and current preferred providers.
    List,
    /// Set the preferred provider for future resolutions.
    Set {
        virtual_name: String,
        provider: String,
    },
}

#[derive(Debug, Subcommand)]
pub enum ProfileAction {
    /// List available resolution profiles.
    List,
    /// Apply a resolution profile for the next upgrade.
    Apply { name: String },
}

#[derive(Debug, Subcommand)]
pub enum EnvAction {
    /// Resolve + materialize a named environment.
    Create {
        name: String,
        #[arg(long, value_name = "manifest.toml")]
        from: Option<String>,
    },
    /// List environments.
    List,
    /// Show resolved identities + option deltas.
    Show { name: String },
    /// Print shell exports (`eval "$(pkg env activate <name>)"`).
    Activate {
        name: String,
        #[arg(long, value_name = "posix|fish")]
        shell: Option<String>,
    },
    /// Re-resolve & rebuild within the manifest's constraints.
    Update { name: String },
    /// Export manifest + resolved identity lock for sharing/CI.
    Export { name: String },
    /// Delete an environment, releasing its store pins.
    Delete { name: String },
}

#[derive(Debug, Subcommand)]
pub enum KeyAction {
    /// List keys in the trust chain.
    List,
    /// Show the delegation chain root → repository → timestamp.
    ShowChain,
    /// Install a new root trust anchor (§10.5.2).
    TrustRoot { file: String },
}

#[derive(Debug, Subcommand)]
pub enum DbAction {
    /// Verify database integrity (§9.3).
    Check,
    /// Rebuild the database from the installed store (§16.1).
    Regenerate,
}

#[derive(Debug, Subcommand)]
pub enum HooksAction {
    /// Show operations that still need a successful retry.
    Status,
    /// Retry all outstanding operations without changing the package set.
    Retry,
}

#[derive(Debug, Subcommand)]
pub enum ConfigAction {
    #[command(about = "Apply imported /etc configuration from /etc/pkg/config.d/*.toml")]
    Apply,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_output_is_concise_by_default_and_flags_are_mutually_exclusive() {
        let cli = Cli::try_parse_from(["pkg", "install", "hello"]).unwrap();
        let Command::Install { flags, .. } = cli.command else {
            panic!("expected install");
        };
        assert!(!flags.output.quiet);
        assert!(!flags.output.verbose);

        assert!(Cli::try_parse_from(["pkg", "install", "--quiet", "--verbose", "hello",]).is_err());
        assert!(Cli::try_parse_from(["pkg", "build", "--quiet", "--verbose", "hello",]).is_err());
        assert!(
            Cli::try_parse_from(["pkg", "rebuild", "--affected", "--quiet", "--verbose",]).is_err()
        );
    }

    #[test]
    fn config_apply_subcommand_parses() {
        let cli = Cli::try_parse_from(["pkg", "config", "apply"]).unwrap();
        let Command::Config {
            action: ConfigAction::Apply,
        } = cli.command
        else {
            panic!("expected config apply");
        };
    }

    #[test]
    fn build_output_flags_are_available_on_every_build_entry_point() {
        for args in [
            &["pkg", "install", "--verbose", "hello"][..],
            &["pkg", "upgrade", "--quiet"][..],
            &["pkg", "build", "--verbose", "hello"][..],
            &["pkg", "rebuild", "--affected", "--quiet"][..],
        ] {
            Cli::try_parse_from(args).unwrap();
        }
    }
}
