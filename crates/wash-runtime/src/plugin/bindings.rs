//! Operator-declared plugin bindings: the host's side of every
//! `interface-binding{name, config}` a workload can ask for.
//!
//! A workload names a binding and supplies config for it; an operator declares
//! what that name *is*. [`PluginBindings`] is the catalog of those
//! declarations, one [`PluginBindingSet`] per plugin id, and
//! [`PluginBindingSet::resolve_by_name`] is where the two meet: the workload's
//! own entries folded together, the host's layer underneath, and — under
//! [`WorkloadConfigPolicy::Deny`] — a refusal for anything the host owns.
//!
//! This is deliberately plugin-agnostic. A plugin contributes a
//! [`BindingSchema`] classifying its keys, and a containment predicate for the
//! ones it marks narrowable. It never sees the difference: by the time
//! [`crate::plugin::HostPlugin::on_workload_bind`] runs, each interface's
//! `config` is already the merged, policy-checked map.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use tracing::{debug, warn};

use super::secret_source::{CatalogName, PluginId, SecretKey, SecretValue, WorkloadGrant};
use crate::wit::{Config, ConfigStr, ConfigValue, WitInterface};

/// The binding name of a plain, unlabeled import.
pub const UNNAMED_BINDING: &str = "";

/// Canonical spelling of a config key: trimmed, kebab-case, lower-case.
///
/// Every comparison in this module goes through here, so `Subject_Allow` and
/// `subject-allow` are one key to the ownership check, the schema, and the
/// merge alike.
///
/// A plugin's own reader looks a key up its own way, and the ownership check compares canonical forms; the two agree today
/// only because every reader happens to be exact-match and lower-case. The
/// first reader that folds case would otherwise make `Deny` bypassable — a
/// workload writes `Subject-Allow`, the ownership check does not recognise it,
/// the reader does. Folding here makes that agreement structural.
///
/// `to_ascii_lowercase` rather than `to_lowercase`: config keys are ASCII, and
/// Unicode casing has the Turkish-İ problem.
#[must_use]
pub fn canonical_key(key: &str) -> String {
    key.trim().replace('_', "-").to_ascii_lowercase()
}

/// A predicate deciding whether a workload's value for a narrowable key is
/// contained by the host's.
///
/// Supplied by the plugin — see [`crate::plugin::HostPlugin::narrows`]. This
/// module has no opinion about what containment means for any key.
pub type NarrowsFn<'a> = &'a dyn Fn(&str, &str, &str) -> bool;

/// A containment predicate that permits nothing, for a schema with no
/// narrowable keys.
pub fn never_narrows() -> NarrowsFn<'static> {
    &|_key: &str, _host: &str, _workload: &str| false
}

/// Who supplies the config for a plugin's bindings.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum WorkloadConfigPolicy {
    /// A workload's own `interface-binding` config supplies it, with the
    /// operator's declaration as a default beneath it.
    Allow,
    /// Host-owned keys come only from the operator. A workload that sets one is
    /// refused at bind, and — once the operator has declared any binding for
    /// this plugin — a workload naming a binding absent from that declaration
    /// is refused rather than handed the base config.
    ///
    /// The default. It costs nothing where nothing is declared: with no
    /// [`BindingSchema`] and no operator config, the host owns no keys and
    /// claims no binding names, so `Deny` refuses exactly what `Allow` does
    /// (nothing). Strictness arrives the moment a plugin names its own keys or
    /// an operator writes a `host.plugins` entry — which is when it is wanted.
    #[default]
    Deny,
    /// `Allow` plus diagnostics: the workload's value still wins and nothing is
    /// refused, but everything [`WorkloadConfigPolicy::Deny`] *would* refuse is
    /// logged.
    ///
    /// A transition tool. Adopting `Deny` is a coordinated change between
    /// whoever writes manifests and whoever writes the host config — and
    /// sharper than it looks, since an operator with no declared bindings
    /// serves every label and declaring *one* refuses all the others. `Warn` is
    /// how that gets found before it bites.
    ///
    /// It deliberately does not change which value wins: the point is that
    /// flipping `Warn` → `Deny` is a no-op when the log is quiet, and a `Warn`
    /// that quietly preferred the host's value would be its own behavior change
    /// and prove nothing. It is defined as "everything `Deny` would refuse"
    /// rather than as a fixed list, so it stays correct however the refusal set
    /// grows.
    Warn,
}

impl WorkloadConfigPolicy {
    /// The spelling used in config files and on the CLI.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::Deny => "deny",
            Self::Warn => "warn",
        }
    }

    /// Whether this mode refuses. Only [`WorkloadConfigPolicy::Deny`] does.
    #[must_use]
    pub fn enforces(self) -> bool {
        self == Self::Deny
    }

    /// Whether this mode reports what `Deny` would refuse.
    #[must_use]
    pub fn reports(self) -> bool {
        self != Self::Allow
    }

    /// Whether this is the default, for `skip_serializing_if`.
    #[must_use]
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

impl std::fmt::Display for WorkloadConfigPolicy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for WorkloadConfigPolicy {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "allow" => Ok(Self::Allow),
            "deny" => Ok(Self::Deny),
            "warn" => Ok(Self::Warn),
            other => anyhow::bail!(
                "unknown workloadConfig {other:?}; expected `allow`, `warn`, or `deny`"
            ),
        }
    }
}

/// Who a config key belongs to.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum KeyOwnership {
    /// The workload may set it freely. The default for any key a schema does
    /// not classify.
    #[default]
    Workload,
    /// The host's alone. A workload that sets it is refused under
    /// [`WorkloadConfigPolicy::Deny`] — an address or a credential has no
    /// meaningful "less".
    Host,
    /// The host declares a ceiling; a workload may set a value the host's
    /// value contains, and is refused if it does not narrow.
    ///
    /// For a grant list, refusing a workload that asked for *less* than it was
    /// given punishes least privilege in the right direction, which is the one
    /// thing a deny mode should never do. A workload that leaves the key unset
    /// takes the whole ceiling, so narrowing is opt-in and the default posture
    /// is still the maximum the operator declared.
    ///
    /// Inert under [`WorkloadConfigPolicy::Allow`], where the host layer is a
    /// default the workload overrides wholesale and no containment is checked.
    HostCeiling,
}

impl KeyOwnership {
    /// Whether the host has any claim on the key.
    #[must_use]
    pub fn is_hosts(self) -> bool {
        self != Self::Workload
    }
}

/// The safer answer when two declarations that turn out to name one key
/// disagree. An alias must never turn a host-owned key back into a
/// workload-owned one merely because that spelling was chosen as the group's
/// representative.
fn stricter_ownership(left: KeyOwnership, right: KeyOwnership) -> KeyOwnership {
    match (left, right) {
        (KeyOwnership::Host, _) | (_, KeyOwnership::Host) => KeyOwnership::Host,
        (KeyOwnership::HostCeiling, _) | (_, KeyOwnership::HostCeiling) => {
            KeyOwnership::HostCeiling
        }
        _ => KeyOwnership::Workload,
    }
}

/// What a plugin declares about its own config keys: who each belongs to, and
/// — optionally — the complete set it reads at all.
///
/// [`KeyOwnership::Host`] and [`KeyOwnership::HostCeiling`] are the keys that
/// decide where a binding connects, as whom, and what it may reach: the ones an
/// operator running under [`WorkloadConfigPolicy::Deny`] must own even when
/// nothing set them. Everything else (a subscription list, a timeout) stays the
/// workload's to write.
///
/// Naming the workload's keys too closes the schema, and a closed schema is
/// checked: a key it does not classify at all is refused wherever it appears,
/// with the nearest spelling suggested. That is what keeps the classification
/// honest — a key added to the plugin's reader and forgotten here fails the
/// first manifest that uses it, loudly, instead of silently becoming
/// workload-writable under `Deny`. A schema that names only the host's keys
/// stays open, and unknown keys pass through.
///
/// List every alias the plugin's own reader accepts. A list naming one spelling
/// of a key the reader takes under two is wrong in both directions: it denies
/// nothing, and it refuses the other spelling as unknown. (Case, whitespace,
/// and `_` vs `-` need no separate entries — see [`canonical_key`].)
///
/// For classified keys, list every spelling under the same ownership class.
/// Some aliases cannot be expressed that way. For example, an operator may
/// name an otherwise unclassified key in `hostOwnedKeys`. Classifying that key
/// only to record an alias would also make it host-owned for every operator.
/// [`BindingSchema::and_aliases`] records that two spellings identify the same
/// key without assigning ownership to it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BindingSchema {
    ownership: BTreeMap<String, KeyOwnership>,
    /// Host ceilings used when the operator leaves a key unset.
    ceiling_defaults: Config,
    /// Every non-representative spelling mapped to the one it stands for, both
    /// already folded by [`canonical_key`]. See
    /// [`BindingSchema::and_aliases`].
    aliases: BTreeMap<String, String>,
    /// Keys a resolved binding must carry a value for, whoever supplied it.
    /// See [`BindingSchema::and_required_keys`].
    required: BTreeSet<String>,
    closed: bool,
    /// See [`BindingSchema::and_independent_keys`].
    independent_keys: bool,
}

impl BindingSchema {
    /// A schema that classifies nothing — every key is the workload's to write,
    /// and nothing is refused as unknown.
    #[must_use]
    pub fn empty() -> Self {
        Self::default()
    }

    /// A schema whose `keys` are [`KeyOwnership::Host`]. Open until
    /// [`BindingSchema::and_workload_owned_keys`] closes it.
    pub fn with_host_owned_keys<I, S>(keys: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        Self::default().classify(keys, KeyOwnership::Host)
    }

    /// Add [`KeyOwnership::HostCeiling`] keys: the host declares the maximum
    /// and a workload may take less. Does not close the schema.
    #[must_use]
    pub fn and_host_ceiling_keys<I, S>(self, keys: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        self.classify(keys, KeyOwnership::HostCeiling)
    }

    /// Declare narrowable keys whose unset value grants a default ceiling.
    ///
    /// Defaults fill keys left unset by operator config and applicable default
    /// bundles, before the workload's narrowing check. Use only values the
    /// plugin already uses when a key is unset; ordinary allowlists should
    /// keep granting nothing.
    #[must_use]
    pub fn and_host_ceiling_defaults<I, K, V>(mut self, defaults: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<str>,
        V: Into<String>,
    {
        for (key, value) in defaults {
            let key = self.canonical(key.as_ref());
            self = self.classify([&key], KeyOwnership::HostCeiling);
            self.ceiling_defaults.insert(key, value.into());
        }
        self
    }

    /// Name the remaining keys this plugin reads, closing the schema: from here
    /// on a key it does not classify is refused as unknown.
    ///
    /// Pass an empty iterator for a plugin whose every key is the host's — the
    /// closing is the point, not the contents.
    #[must_use]
    pub fn and_workload_owned_keys<I, S>(mut self, keys: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        self = self.classify(keys, KeyOwnership::Workload);
        self.closed = true;
        self
    }

    /// Declare pairs of spellings as the same key.
    ///
    /// Aliases define key identity only; they do not assign ownership or
    /// precedence. This is useful for keys a plugin reads under multiple names
    /// without classifying them, such as an operator's `hostOwnedKeys`.
    ///
    /// The first spelling is used as the representative. Pairs may overlap:
    /// `(a, b)` and `(b, c)` make all three spellings one key.
    #[must_use]
    pub fn and_aliases<I, S>(mut self, pairs: I) -> Self
    where
        I: IntoIterator<Item = (S, S)>,
        S: AsRef<str>,
    {
        for (representative, alias) in pairs {
            let left = canonical_key(representative.as_ref());
            let right = canonical_key(alias.as_ref());
            // Whichever group each side already belongs to. A spelling nobody
            // has mentioned stands for itself.
            let keep = self.canonical(&left);
            let absorbed = self.canonical(&right);
            if keep == absorbed {
                // The fold itself can make two explicitly declared spellings
                // equal (`some_key` and `some-key`). Keep a self-mapping so
                // the declaration still marks this as a key the schema
                // identifies; otherwise alias-only schemas silently become
                // empty and resolution compares the spellings verbatim.
                self.aliases.insert(left, keep);
                continue;
            }
            for spelling in self.aliases.values_mut() {
                if *spelling == absorbed {
                    spelling.clone_from(&keep);
                }
            }
            // Every spelling maps, the representative included. That is what
            // makes `identifies` answer the same for both sides of a pair,
            // and an entry mapping to itself costs one lookup.
            for spelling in [left, right, absorbed.clone(), keep.clone()] {
                self.aliases.insert(spelling, keep.clone());
            }
            // Re-key anything already classified under the absorbed spelling,
            // so a schema is the same whichever order it was built in.
            if let Some(ownership) = self.ownership.remove(&absorbed) {
                self.ownership
                    .entry(keep)
                    .and_modify(|existing| {
                        *existing = stricter_ownership(*existing, ownership);
                    })
                    .or_insert(ownership);
            }
        }
        self
    }

    /// Keys a binding must resolve a value for, from any layer.
    ///
    /// Not an ownership class: this says nothing about *who* may write the
    /// key, only that somebody must. The case it exists for is an address. A
    /// binding that resolves without one either fails later with a worse
    /// message, or — where a plugin's WIT takes configuration as a call
    /// argument rather than from the manifest — is quietly completed by the
    /// guest, which puts untrusted component code in charge of where the host
    /// process connects.
    ///
    /// Checked against the fully resolved binding, after every layer and
    /// default bundle, so an operator's base, a named binding, or the
    /// workload's own entry all satisfy it. Refused under every policy: a
    /// binding with no address is not a thing `allow` should be able to permit.
    #[must_use]
    pub fn and_required_keys<I, S>(mut self, keys: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        for key in keys {
            let key = self.canonical(key.as_ref());
            self.required.insert(key);
        }
        self
    }

    /// Each key stands alone: the plugin reads every key by itself, and no key
    /// changes what another means. Then an entry-level plugin secret not
    /// granted to a workload is withheld from it rather than failing the bind.
    /// Never set it for connection config: withholding a credential there
    /// would leave the connection to whatever the rest of the layer allows,
    /// such as an anonymous one.
    #[must_use]
    pub fn and_independent_keys(mut self) -> Self {
        self.independent_keys = true;
        self
    }

    /// Whether [`BindingSchema::and_independent_keys`] was declared.
    pub fn has_independent_keys(&self) -> bool {
        self.independent_keys
    }

    /// The keys [`BindingSchema::and_required_keys`] declared, sorted.
    pub fn required_keys(&self) -> impl Iterator<Item = &str> {
        self.required.iter().map(String::as_str)
    }

    /// The identity of `key` for this plugin: the [`canonical_key`] fold, then
    /// whatever [`BindingSchema::and_aliases`] declared.
    ///
    /// Two keys are the same key exactly when this returns the same string for
    /// both.
    #[must_use]
    pub fn canonical(&self, key: &str) -> String {
        let folded = canonical_key(key);
        self.aliases.get(&folded).cloned().unwrap_or(folded)
    }

    /// Whether this plugin has said anything about how `key` is spelled —
    /// either by classifying it or by declaring an alias for it.
    ///
    /// What separates a key whose spellings this schema can fold from one it
    /// must compare verbatim. A plugin that hands `interface.config` to a
    /// component untouched classifies nothing, and folding two keys a guest
    /// chose would merge two settings that were never one.
    #[must_use]
    pub fn identifies(&self, key: &str) -> bool {
        let folded = canonical_key(key);
        self.aliases.contains_key(&folded) || self.ownership.contains_key(&self.canonical(key))
    }

    /// Whether `a` and `b` are one key to this plugin: by [`Self::canonical`]
    /// where it [identifies](Self::identifies) both, else only if spelled the
    /// same.
    #[must_use]
    pub fn same_key(&self, a: &str, b: &str) -> bool {
        if self.identifies(a) && self.identifies(b) {
            self.canonical(a) == self.canonical(b)
        } else {
            a == b
        }
    }

    /// Classify `keys`, keeping the strictest answer where one is already
    /// there.
    ///
    /// Strictest rather than last: two spellings a plugin classified
    /// separately land on one slot once an alias joins them, and which of them
    /// is the group's representative must not decide whether the key is the
    /// host's. Declaring one key under two ownerships is a plugin bug either
    /// way; this is which way it fails.
    fn classify<I, S>(mut self, keys: I, ownership: KeyOwnership) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        for key in keys {
            let key = self.canonical(key.as_ref());
            self.ownership
                .entry(key)
                .and_modify(|existing| *existing = stricter_ownership(*existing, ownership))
                .or_insert(ownership);
        }
        self
    }

    /// How this plugin classifies `key` (any spelling).
    #[must_use]
    pub fn ownership(&self, key: &str) -> KeyOwnership {
        self.ownership
            .get(&self.canonical(key))
            .copied()
            .unwrap_or_default()
    }

    /// The keys the host has any claim on, in canonical spelling.
    pub fn host_owned_keys(&self) -> impl Iterator<Item = &str> {
        self.ownership
            .iter()
            .filter(|(_, o)| o.is_hosts())
            .map(|(k, _)| k.as_str())
    }

    /// Whether the plugin itself gives the host a claim on `key`.
    #[must_use]
    pub fn owns(&self, key: &str) -> bool {
        self.ownership(key).is_hosts()
    }

    /// Whether the plugin named every key it reads, so unknown keys are refused.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.closed
    }

    /// Whether this schema says nothing at all.
    ///
    /// Load-bearing: [`PluginBindingSet::is_passthrough`] skips resolution
    /// entirely for a plugin nobody has said anything about, so every way of
    /// saying something has to count here. A schema that declared only aliases
    /// or only required keys and still read as empty would have those
    /// declarations silently skipped.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.ownership.is_empty()
            && self.aliases.is_empty()
            && self.required.is_empty()
            && !self.closed
    }

    /// Whether `key` (any spelling) is one this plugin reads.
    fn knows(&self, key: &str) -> bool {
        self.ownership.contains_key(&self.canonical(key))
    }

    /// Every key of `config` this plugin does not read, sorted, each with the
    /// closest known spelling where there is an obvious one.
    ///
    /// Empty on an open schema.
    fn unknown_keys<'a>(
        &self,
        keys: impl IntoIterator<Item = &'a String>,
    ) -> Vec<(String, Option<String>)> {
        if !self.closed {
            return Vec::new();
        }
        let mut unknown: Vec<(String, Option<String>)> = keys
            .into_iter()
            .filter(|key| !self.knows(key))
            .map(|key| (key.clone(), self.nearest(key).map(str::to_string)))
            .collect();
        // Sorted: `config` is a `HashMap`, and the same input has to be
        // reported with the same message every time.
        unknown.sort();
        unknown
    }

    /// Refuse any key of `config` this plugin does not read, naming `owner` as
    /// where it was written.
    ///
    /// A no-op on an open schema.
    ///
    /// # Errors
    ///
    /// Names every unrecognized key, sorted, with the closest known spelling
    /// where there is an obvious one.
    pub fn reject_unknown_keys(&self, config: &Config, owner: &str) -> anyhow::Result<()> {
        self.reject_unknown_key_names(config.keys(), owner)
    }

    /// [`Self::reject_unknown_keys`] over bare key names, for keys whose
    /// values are not known yet.
    fn reject_unknown_key_names<'a>(
        &self,
        keys: impl IntoIterator<Item = &'a String>,
        owner: &str,
    ) -> anyhow::Result<()> {
        let unknown = self.unknown_keys(keys);
        if unknown.is_empty() {
            return Ok(());
        }
        anyhow::bail!(
            "{owner} sets {}, which this plugin does not read. A key it does not recognize is \
             silently ignored, so a typo in a grant or a credential would leave the binding \
             configured as if nothing had been written",
            describe_unknown(&unknown),
        )
    }

    /// The known key closest to `key`, when one is close enough to be worth
    /// naming — a single edit away.
    ///
    /// Every candidate here is one edit away, so "closest" has to be decided on
    /// something else: the longest shared prefix, then the spelling. Taking
    /// whichever sorted first instead made the suggestion arbitrary between two
    /// equally-near keys — `bucket-allow` offered for a typo of `subject-allow`
    /// reads as the wrong key rather than as a near miss.
    fn nearest(&self, key: &str) -> Option<&str> {
        let key = self.canonical(key);
        self.ownership
            .keys()
            .filter(|known| within_one_edit(&key, known))
            .max_by(|a, b| {
                common_prefix_len(&key, a)
                    .cmp(&common_prefix_len(&key, b))
                    // Reversed, so the tie-break is still "first spelling".
                    .then_with(|| b.cmp(a))
            })
            .map(String::as_str)
    }
}

/// `` `a` (did you mean `b`?), `c` `` for an unknown-key list.
fn describe_unknown(unknown: &[(String, Option<String>)]) -> String {
    unknown
        .iter()
        .map(|(key, near)| match near {
            Some(near) => format!("`{key}` (did you mean `{near}`?)"),
            None => format!("`{key}`"),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// How many leading characters `a` and `b` share.
fn common_prefix_len(a: &str, b: &str) -> usize {
    a.chars().zip(b.chars()).take_while(|(x, y)| x == y).count()
}

/// Whether `a` and `b` differ by at most one insertion, deletion, or
/// substitution.
///
/// Enough to catch what a suggestion is for — a dropped letter (`subject-alow`)
/// or a fat-fingered one — without turning every unrelated key into a guess.
fn within_one_edit(a: &str, b: &str) -> bool {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    let (short, long) = if a.len() <= b.len() {
        (&a, &b)
    } else {
        (&b, &a)
    };
    if long.len() - short.len() > 1 {
        return false;
    }
    let same_length = short.len() == long.len();
    let (mut i, mut j, mut edited) = (0, 0, false);
    while let (Some(s), Some(l)) = (short.get(i), long.get(j)) {
        if s == l {
            i += 1;
            j += 1;
            continue;
        }
        if edited {
            return false;
        }
        edited = true;
        // A substitution consumes both; an insertion consumes only the longer.
        if same_length {
            i += 1;
        }
        j += 1;
    }
    true
}

/// A config key whose value a plugin-backed `secrets:` catalog entry supplies,
/// resolved through that plugin each time a workload binds.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PluginSecretRef {
    /// The `secrets:` entry, named in errors.
    pub source: CatalogName,
    /// The plugin that resolves it, through `wasmcloud:host/secret-source`.
    pub plugin: PluginId,
    /// The key that plugin is asked for.
    pub key: SecretKey,
    /// The workloads that may have its value.
    pub grant: WorkloadGrant,
}

/// One plugin's operator declaration: a base config, the named bindings it
/// serves, and who may configure them.
///
/// Stored as the same [`Config`] a manifest's entries carry, so an operator's
/// config and a workload's go through exactly the same plugin parser — an
/// operator cannot write a value the manifest parser would have rejected.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PluginBindingSet {
    plugin_id: String,
    base: Config,
    bindings: BTreeMap<String, Config>,
    /// Keys of `base`/`bindings` whose values are still to come from a plugin
    /// secret. Cleared per layer once [`Self::fill_plugin_secrets`] fills it.
    base_secrets: HashMap<String, PluginSecretRef>,
    binding_secrets: BTreeMap<String, HashMap<String, PluginSecretRef>>,
    /// Entry-level keys withheld from the workload being bound, by the
    /// schema's identity for each. Each still counts as set, so a default
    /// bundle never stands in for one.
    withheld: BTreeSet<String>,
    declared_host_owned: BTreeSet<String>,
    workload_config: WorkloadConfigPolicy,
    default_bundles: Vec<DefaultBundle>,
    allowed_hosts: Arc<[crate::host::allowed_hosts::AllowedHost]>,
    allowed_ip_name_lookups: Arc<[crate::host::allowed_ip_name::AllowedIpName]>,
    allowed_host_loopback_ports: Arc<[crate::host::allowed_loopback::AllowedLoopbackPort]>,
    egress_policy_declared: bool,
    tls_policy: Option<Arc<crate::plugin::PluginTlsPolicy>>,
}

/// A set of defaults that applies only when nobody set its anchor key.
///
/// The case it exists for is TLS material, which is valid only for the address
/// it was issued for: an operator who points a binding at
/// `nats://external:4222` and sets no TLS must not inherit the *cluster's*
/// certs — a confusing handshake failure at best, and at worst a success
/// against something that accepts them.
///
/// Anchored on one key rather than on "any key in the bundle", so an operator
/// keeping the cluster address while bringing their own CA still gets the rest.
#[derive(Debug, Clone, PartialEq, Eq)]
struct DefaultBundle {
    anchor: String,
    entries: Vec<(String, String)>,
    unless_any: Vec<String>,
}

impl PluginBindingSet {
    /// An empty declaration for `plugin_id`.
    pub fn new(plugin_id: impl Into<String>) -> Self {
        Self {
            plugin_id: plugin_id.into(),
            ..Self::default()
        }
    }

    /// Config applied to every binding of this plugin, named or not.
    #[must_use]
    pub fn with_base(mut self, config: Config) -> Self {
        self.base = config;
        self
    }

    /// Declare the binding `name`, with config layered over the base.
    #[must_use]
    pub fn with_binding(mut self, name: impl Into<String>, config: Config) -> Self {
        self.bindings.insert(name.into(), config);
        self
    }

    /// Keys of the base layer that a plugin secret supplies at bind. A key
    /// here must not also be in [`Self::with_base`]'s config.
    #[must_use]
    pub fn with_base_secrets(mut self, secrets: HashMap<String, PluginSecretRef>) -> Self {
        self.base_secrets = secrets;
        self
    }

    /// [`Self::with_base_secrets`] for binding `name`.
    #[must_use]
    pub fn with_binding_secrets(
        mut self,
        name: impl Into<String>,
        secrets: HashMap<String, PluginSecretRef>,
    ) -> Self {
        if !secrets.is_empty() {
            self.binding_secrets.insert(name.into(), secrets);
        }
        self
    }

    /// Keys the operator claims for the host even though nothing here sets
    /// them — the `hostOwnedKeys` list.
    #[must_use]
    pub fn with_host_owned_keys<I, S>(mut self, keys: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        self.declared_host_owned
            .extend(keys.into_iter().map(|k| canonical_key(k.as_ref())));
        self
    }

    /// Whether a workload may write host-owned keys for this plugin.
    #[must_use]
    pub fn with_workload_config(mut self, workload_config: WorkloadConfigPolicy) -> Self {
        self.workload_config = workload_config;
        self
    }

    /// Declares the network ceiling a native plugin must enforce.
    #[must_use]
    pub fn with_egress_policy(
        mut self,
        allowed_hosts: Arc<[crate::host::allowed_hosts::AllowedHost]>,
        allowed_ip_name_lookups: Arc<[crate::host::allowed_ip_name::AllowedIpName]>,
        allowed_host_loopback_ports: Arc<[crate::host::allowed_loopback::AllowedLoopbackPort]>,
    ) -> Self {
        self.allowed_hosts = allowed_hosts;
        self.allowed_ip_name_lookups = allowed_ip_name_lookups;
        self.allowed_host_loopback_ports = allowed_host_loopback_ports;
        self.egress_policy_declared = true;
        self
    }

    /// Builds the declared policy under the host's own socket policy.
    ///
    /// A plugin nobody declared a ceiling for remains unmanaged: `None` here,
    /// and no check on that plugin's endpoints. A declaration that names none
    /// of the three lists is a deny-all ceiling, which is why the config path
    /// declares one only when the operator wrote a list.
    #[must_use]
    pub fn egress_policy(
        &self,
        socket_policy: &crate::sockets::policy::SocketPolicy,
    ) -> Option<Arc<crate::plugin::PluginEgressPolicy>> {
        if !self.egress_policy_declared {
            return None;
        }
        Some(Arc::new(crate::plugin::PluginEgressPolicy::new(
            Arc::clone(&self.allowed_hosts),
            Arc::clone(&self.allowed_ip_name_lookups),
            Arc::clone(&self.allowed_host_loopback_ports),
            socket_policy,
        )))
    }

    /// Declares the TLS trust the `tls` blocks on the plugin's `allowedHosts`
    /// resolved to.
    #[must_use]
    pub fn with_tls_policy(mut self, policy: Arc<crate::plugin::PluginTlsPolicy>) -> Self {
        self.tls_policy = Some(policy);
        self
    }

    /// The declared TLS trust, if any entry declared `tls`.
    #[must_use]
    pub fn tls_policy(&self) -> Option<Arc<crate::plugin::PluginTlsPolicy>> {
        self.tls_policy.clone()
    }

    /// Seed `key` on the base layer only if the operator did not set it — how a
    /// CLI flag supplies a fallback without overriding the config file.
    #[must_use]
    pub fn with_default(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.base
            .entry(canonical_key(&key.into()))
            .or_insert_with(|| ConfigValue::Text(value.into()));
        self
    }

    /// Seed `entries` on every binding, but only where nobody set `anchor`.
    ///
    /// Unlike [`PluginBindingSet::with_default`], which is a construction-time
    /// seed into the base layer, a bundle is evaluated at **resolve time**.
    /// That is not a detail: under [`WorkloadConfigPolicy::Allow`] a *workload*
    /// can set the anchor, and a bundle seeded into the base at startup would
    /// already be sitting there when the workload's value lands — the same bug
    /// the anchor exists to prevent, one layer down.
    ///
    /// Within a bundle each entry is `or_insert`; the bundle as a whole is
    /// all-or-nothing on the anchor. A skipped bundle is logged, or an operator
    /// has no way to learn the rest of it did not come along.
    #[must_use]
    pub fn with_default_bundle<I, K, V>(self, anchor: impl AsRef<str>, entries: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<str>,
        V: Into<String>,
    {
        self.with_default_bundle_unless_any(anchor, entries, std::iter::empty::<&str>())
    }

    /// [`PluginBindingSet::with_default_bundle`], also skipped when any of
    /// `keys` is set, pending a secret, or withheld.
    #[must_use]
    pub fn with_default_bundle_unless_any<I, K, V, J, S>(
        mut self,
        anchor: impl AsRef<str>,
        entries: I,
        keys: J,
    ) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<str>,
        V: Into<String>,
        J: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let entries: Vec<(String, String)> = entries
            .into_iter()
            .map(|(k, v)| (canonical_key(k.as_ref()), v.into()))
            .collect();
        if !entries.is_empty() {
            self.default_bundles.push(DefaultBundle {
                anchor: canonical_key(anchor.as_ref()),
                entries,
                unless_any: keys
                    .into_iter()
                    .map(|key| canonical_key(key.as_ref()))
                    .collect(),
            });
        }
        self
    }

    /// The plugin this declaration is for.
    #[must_use]
    pub fn plugin_id(&self) -> &str {
        &self.plugin_id
    }

    /// Who may configure this plugin's bindings.
    #[must_use]
    pub fn workload_config(&self) -> WorkloadConfigPolicy {
        self.workload_config
    }

    /// The names the operator declared, sorted.
    pub fn binding_names(&self) -> impl Iterator<Item = &str> {
        self.bindings.keys().map(String::as_str)
    }

    /// Whether skipping the unnamed layer can skip operator restrictions.
    /// Pending secrets count conservatively because their values are unknown.
    pub(crate) fn unnamed_binding_restricts(&self, schema: &BindingSchema) -> bool {
        self.binding_secrets
            .get(UNNAMED_BINDING)
            .is_some_and(|secrets| !secrets.is_empty())
            || self.bindings.get(UNNAMED_BINDING).is_some_and(|layer| {
                layer.iter().any(|(key, value)| {
                    self.ownership_of(key, schema) != KeyOwnership::Workload
                        || !self.base.iter().any(|(base_key, base_value)| {
                            (base_key == key
                                || (schema.identifies(key)
                                    && schema.canonical(base_key) == schema.canonical(key)))
                                && base_value == value
                        })
                })
            })
    }

    /// Whether this name is permitted by the operator's binding declarations.
    pub(crate) fn permits_binding_name(&self, binding: &str, schema: &BindingSchema) -> bool {
        binding == UNNAMED_BINDING
            || self.bindings.contains_key(binding)
            || (self.named_binding_names().next().is_none()
                && !self.unnamed_binding_restricts(schema))
    }

    /// The operator's config for `binding`: the base with the named entry
    /// layered over it, in the spellings the operator wrote.
    #[must_use]
    pub fn host_layer(&self, binding: &str) -> Config {
        self.host_layer_with(binding, &BindingSchema::empty())
    }

    /// [`Self::host_layer`], collapsing two spellings of one key.
    ///
    /// The operator's own layers need this as much as the workload's: a base
    /// that writes `Subject_Allow` and a binding that writes `subject-allow`
    /// are one grant, and `extend` alone would leave both in the map for a
    /// plugin to pick between.
    #[must_use]
    fn host_layer_with(&self, binding: &str, schema: &BindingSchema) -> Config {
        // Normalize each operator layer on its own before applying precedence
        // between them. Besides collapsing aliases written within `base`, the
        // ordering makes the result stable if a caller reaches this helper
        // without first running the conflict validation performed at startup
        // and by `resolve`.
        let mut layer = Config::new();
        extend_layer(&mut layer, &self.base, schema);
        if let Some(named) = self.bindings.get(binding) {
            extend_layer(&mut layer, named, schema);
        }
        layer
    }

    /// Every key the host owns for this plugin: the schema's, plus this entry's
    /// `hostOwnedKeys`.
    ///
    /// Both terms are explicit, because **providing a value is not claiming a
    /// key**: an operator who writes `max-in-flight: 32` is setting a default a
    /// workload may override, and one who wants it locked names it in
    /// `hostOwnedKeys`.
    ///
    /// Reporting only. Enforcement is [`Self::ownership_of`], per key, which is
    /// the same union asked one key at a time — so the operator's keys are
    /// reported under the identity that will be enforced, not as written.
    #[must_use]
    pub fn effective_host_owned(&self, schema: &BindingSchema) -> BTreeSet<String> {
        schema
            .host_owned_keys()
            .map(str::to_string)
            .chain(
                self.declared_host_owned
                    .iter()
                    .map(|key| schema.canonical(key)),
            )
            .collect()
    }

    /// How `key` resolves for this plugin, after the operator's own
    /// declaration.
    ///
    /// `hostOwnedKeys` upgrades a narrowable key to [`KeyOwnership::Host`]:
    /// naming a key explicitly reads as "mine", and it hands an operator a
    /// per-key opt-out of narrowing without needing a change to the plugin.
    ///
    /// Matched on the plugin's own notion of key identity, so an operator
    /// names a key once and claims every spelling the plugin reads it under.
    /// The list is the operator's, not the plugin's, so it is the one place
    /// that cannot be made alias-correct by enumerating spellings: a claim
    /// covering one spelling of a key its reader takes under two claims
    /// nothing at all.
    #[must_use]
    pub fn ownership_of(&self, key: &str, schema: &BindingSchema) -> KeyOwnership {
        let key = schema.canonical(key);
        if self
            .declared_host_owned
            .iter()
            .any(|declared| schema.canonical(declared) == key)
        {
            return KeyOwnership::Host;
        }
        schema.ownership(&key)
    }

    /// Whether resolution can hand back the workload's config untouched.
    ///
    /// Independent of the policy: `Deny` with nothing declared anywhere owns no
    /// keys, claims no names, and knows no schema to check against, so it
    /// refuses exactly what `Allow` would. That is what makes `Deny` a safe
    /// default for a host whose operator has written no `host.plugins` at all.
    fn is_passthrough(&self, schema: &BindingSchema) -> bool {
        self.base.is_empty()
            && self.bindings.is_empty()
            && !self.has_plugin_secrets()
            && schema.is_empty()
            && self.declared_host_owned.is_empty()
            && self.default_bundles.is_empty()
    }

    /// The binding name an interface routes under: its `(implements ..)` label,
    /// or the unnamed binding. See [`binding_of`].
    pub(crate) fn binding_name<'a>(&self, interface: &'a WitInterface) -> &'a str {
        binding_of(&self.plugin_id, interface.name.as_deref()).unwrap_or(UNNAMED_BINDING)
    }

    /// Fold every entry a workload wrote for one binding into a single config.
    ///
    /// A binding is described by the manifest as a whole rather than by any one
    /// entry: the connection settings belong on the entry that imports the
    /// interface, while subscriptions belong on the entry that exports a
    /// handler. Reading each entry as a complete spec would refuse that split
    /// and leave authors copying the connection into every entry, where a later
    /// edit to one copy quietly gives one binding two configurations.
    ///
    /// This has to happen *before* the host layer lands. Applying the host
    /// layer per entry and folding afterwards makes an operator-set key that a
    /// workload overrides on one entry and not another come back differing
    /// between them, and be refused as a conflict the workload never wrote.
    ///
    /// # Errors
    ///
    /// Two entries of one binding setting the same key to different values.
    /// The entries open one connection checked against one grant, so a key they
    /// disagree about has no answer that can be picked here. The message names
    /// the key and not the values — they may be credentials.
    fn fold_workload_entries<'a>(
        &self,
        interfaces: &[&'a WitInterface],
        schema: &BindingSchema,
    ) -> anyhow::Result<BTreeMap<&'a str, Config>> {
        // Entries arrive out of a `HashSet`, so they are ordered before they
        // are folded: a manifest that cannot be deployed has to be refused with
        // the same key named every time.
        let mut ordered = interfaces.to_vec();
        ordered.sort_by_cached_key(|interface| {
            let keys: Vec<&str> = interface.config.keys().map(String::as_str).collect();
            (interface.instance(), keys.join(","))
        });

        let mut folded: BTreeMap<&str, Config> = BTreeMap::new();
        for interface in ordered {
            let binding = self.binding_name(interface);
            let config = folded.entry(binding).or_default();
            for (key, value) in &interface.config {
                // Two spellings are one key only where the plugin says so.
                // `subject_allow` and `subject-allow` are one grant, because
                // `wasmcloud:nats` reads them as one. A pair of keys a *guest*
                // chose — `wasi:config` hands `interface.config` to the
                // component verbatim — are two settings, and folding them
                // would refuse a manifest that is fine.
                let matched = config
                    .iter()
                    .find(|(k, _)| schema.same_key(key, k))
                    .map(|(k, v)| (k.clone(), v.clone()));
                match matched {
                    Some((spelling, existing)) if existing != *value => anyhow::bail!(
                        // Named by the spelling the plugin itself uses, so one
                        // manifest is refused with one message however its
                        // entries spelled the key; the written spellings follow
                        // only when they differ from it.
                        "conflicting values for `{}`{} across the entries of binding `{}`; \
                         the entries of one binding are folded into a single configuration, so \
                         a key more than one of them sets must agree",
                        if schema.knows(key) {
                            schema.canonical(key)
                        } else {
                            key.clone()
                        },
                        if spelling == *key {
                            String::new()
                        } else {
                            format!(" (written `{spelling}` and `{key}`, which are one key)")
                        },
                        describe_binding(binding),
                    ),
                    // Already present, and agreeing. Keep the spelling that is
                    // there rather than the one this entry used: the folded map
                    // is handed back to the plugin as `interface.config`, and a
                    // key nobody wrote is a key a plugin reading its config as
                    // user data cannot find.
                    Some(_) => {}
                    None => {
                        config.insert(key.clone(), value.clone());
                    }
                }
            }
        }
        Ok(folded)
    }

    /// Resolve every binding a plugin matched: fold the workload's entries by
    /// label, then apply the host layer and the policy once per label.
    ///
    /// Keyed by label rather than by interface because one label is one
    /// binding — one connection, one grant — however many entries a manifest
    /// splits it across.
    ///
    /// # Errors
    ///
    /// A fold conflict, or — under [`WorkloadConfigPolicy::Deny`] — the first
    /// binding whose config the policy refuses. Bindings are resolved in name
    /// order, so a manifest that cannot be deployed is refused with the same
    /// message every time.
    pub fn resolve_by_name(
        &self,
        interfaces: &HashSet<WitInterface>,
        schema: &BindingSchema,
        narrows: NarrowsFn<'_>,
    ) -> anyhow::Result<BTreeMap<String, Config>> {
        let borrowed: Vec<&WitInterface> = interfaces.iter().collect();
        let folded = self.fold_workload_entries(&borrowed, schema)?;
        if self.is_passthrough(schema) {
            return Ok(folded
                .into_iter()
                .map(|(name, config)| (name.to_string(), config))
                .collect());
        }

        let mut resolved = BTreeMap::new();
        for (binding, workload) in folded {
            resolved.insert(
                binding.to_string(),
                self.resolve(binding, &workload, schema, narrows)?,
            );
        }
        Ok(resolved)
    }

    /// Stamp the configs `resolve_by_name` produced back onto `interfaces`.
    ///
    /// Every entry of one label carries the same folded, checked map, so a
    /// plugin reading `interface.config` in either bind callback sees the whole
    /// binding rather than the fragment that entry happened to declare.
    #[must_use]
    pub fn apply_resolved(
        &self,
        interfaces: &HashSet<WitInterface>,
        resolved: &BTreeMap<String, Config>,
    ) -> HashSet<WitInterface> {
        interfaces
            .iter()
            .map(|interface| {
                let mut stamped = interface.clone();
                if let Some(config) = resolved.get(self.binding_name(interface)) {
                    stamped.config = config.clone();
                }
                stamped
            })
            .collect()
    }

    /// Merge the operator's declaration for `binding` with what a workload
    /// wrote, refusing under [`WorkloadConfigPolicy::Deny`] what the host owns.
    ///
    /// Precedence, lowest first: schema defaults, applicable default bundles,
    /// operator base, named binding, then accepted workload config. Bundles
    /// fill only missing keys and are suppressed by explicit anchors or
    /// exclusions, including workload values. Pending and withheld secret keys
    /// count as set. The effective host layer is the narrowing ceiling.
    ///
    /// Values are compared by canonical key, so a workload's `subject_allow`
    /// replaces the operator's `subject-allow` rather than sitting beside it.
    /// Under `Deny` no key the host owns survives the check, so that ordering
    /// only ever applies to keys the workload is entitled to write.
    ///
    /// # Errors
    ///
    /// Under `Deny`: a `binding` name the operator did not declare, a workload
    /// config that sets a [`KeyOwnership::Host`] key, one that widens a
    /// [`KeyOwnership::HostCeiling`] key, or one that sets a key a closed
    /// schema does not know. Under [`WorkloadConfigPolicy::Warn`] the same
    /// findings are logged and resolution proceeds; under
    /// [`WorkloadConfigPolicy::Allow`] they are neither.
    pub fn resolve(
        &self,
        binding: &str,
        workload: &Config,
        schema: &BindingSchema,
        narrows: NarrowsFn<'_>,
    ) -> anyhow::Result<Config> {
        anyhow::ensure!(
            self.base_secrets.is_empty() && !self.binding_secrets.contains_key(binding),
            "binding {} of `host.plugins` entry `{}` reads a plugin secret that was not resolved",
            describe_binding(binding),
            self.plugin_id
        );
        reject_conflicting_spellings(
            &self.base,
            schema,
            &format!("`host.plugins` entry `{}`", self.plugin_id),
        )?;
        if let Some(named) = self.bindings.get(binding) {
            reject_conflicting_spellings(
                named,
                schema,
                &format!(
                    "`host.plugins` entry `{}` binding `{binding}`",
                    self.plugin_id
                ),
            )?;
        }

        let mut resolved = self.host_layer_with(binding, schema);
        self.apply_defaults(binding, &mut resolved, workload, schema, &BTreeSet::new());
        if self.workload_config.reports() {
            let findings = self.findings(binding, workload, &resolved, schema, narrows);
            if !findings.is_empty() {
                if self.workload_config.enforces() {
                    anyhow::bail!("{}", findings.join("; "));
                }
                for finding in findings {
                    warn!(
                        plugin_id = %self.plugin_id,
                        binding = describe_binding(binding),
                        "`workloadConfig: deny` would refuse this workload — {finding}"
                    );
                }
            }
        }

        for (key, value) in workload {
            layer_insert(&mut resolved, key, value, schema);
        }

        // After the bundles, so a default that supplies the address counts,
        // and outside the policy branch above, because this is not a question
        // about who wrote the key.
        let missing: Vec<String> = schema
            .required_keys()
            .filter(|key| lookup(&resolved, key, schema).is_none())
            .map(|key| format!("`{key}`"))
            .collect();
        anyhow::ensure!(
            missing.is_empty(),
            "binding {} resolves without {}, which this plugin requires. Set {} under this \
             plugin's `host.plugins` entry, or in the workload's own entry for it; a binding \
             that resolves without {} would leave the plugin to be told at call time, by the \
             component",
            describe_binding(binding),
            missing.join(", "),
            if missing.len() == 1 { "it" } else { "them" },
            if missing.len() == 1 { "it" } else { "them" },
        );
        Ok(resolved)
    }

    /// Everything `Deny` would refuse about `workload`, in a stable order.
    ///
    /// One function for both modes, so `Warn` reports exactly what `Deny`
    /// enforces however the refusal set grows.
    fn findings(
        &self,
        binding: &str,
        workload: &Config,
        host_layer: &Config,
        schema: &BindingSchema,
        narrows: NarrowsFn<'_>,
    ) -> Vec<String> {
        let mut findings = Vec::new();

        // Undeclared labels use only the base. Named declarations close the
        // list, as does an unnamed layer carrying a host-owned key, a ceiling,
        // or a value different from the base. Otherwise selecting a label
        // could skip tenant scoping on the plain-import default route.
        // Empty unnamed layers and repeated workload-owned defaults leave
        // labels open. Restrictions for every binding belong in the base.
        if !self.permits_binding_name(binding, schema) {
            let restrictions = if self.unnamed_binding_restricts(schema) {
                format!(
                    "; binding {} carries restrictions, so labels must be declared explicitly \
                     or restrictions moved to `base` (the entry's `config`)",
                    describe_binding(UNNAMED_BINDING),
                )
            } else {
                String::new()
            };
            findings.push(format!(
                "this plugin declares bindings{} and `{binding}` is not among them; add it under \
                 `host.plugins` entry `{}`'s `bindings`{restrictions}",
                self.describe_available(),
                self.plugin_id,
            ));
        }

        let unknown = schema.unknown_keys(workload.keys());
        if !unknown.is_empty() {
            findings.push(format!(
                "it sets {}, which this plugin does not read; a key it does not recognize is \
                 silently ignored, so a typo in a grant or a credential would leave the binding \
                 configured as if nothing had been written",
                describe_unknown(&unknown),
            ));
        }

        let keys: Vec<&String> = workload.keys().collect();

        let mut refused: Vec<String> = Vec::new();
        for key in &keys {
            if self.ownership_of(key, schema) == KeyOwnership::Host {
                refused.push(format!("`{key}`"));
            }
        }
        if !refused.is_empty() {
            findings.push(format!(
                "it sets {}, which belong to the operator; a manifest that set them could point \
                 itself at another backend, widen its own grant, or decide how much host time \
                 its connections take. Remove them from the manifest, or ask the operator to \
                 declare them under `host.plugins`",
                refused.join(", "),
            ));
        }

        for key in keys {
            if self.ownership_of(key, schema) != KeyOwnership::HostCeiling {
                continue;
            }
            let Some(workload_value) = workload.value(key) else {
                continue;
            };
            match lookup(host_layer, key, schema) {
                // No ceiling was declared, so nothing contains the request. An
                // ungranted allowlist has to resolve to empty, not to whatever
                // the manifest wrote.
                None => findings.push(format!(
                    "it sets `{key}`, which this host declares no ceiling for; a grant the \
                     operator never declared cannot be narrowed into"
                )),
                Some(ceiling)
                    if !narrows(
                        &schema.canonical(key),
                        ceiling.expose(),
                        workload_value.expose(),
                    ) =>
                {
                    findings.push(format!(
                        "`{key}: {workload_value}` is not within the grant this host declared \
                         (`{ceiling}`){}. A workload may narrow a grant, never widen one",
                        // The predicate is the only thing that knows what
                        // containment means, so it is also what localizes the
                        // failure: re-ask it per element to name the one that
                        // does not fit.
                        match first_widening_element(
                            &schema.canonical(key),
                            ceiling.expose(),
                            workload_value,
                            narrows
                        ) {
                            Some(element) => format!(" — `{element}` is outside it"),
                            None => String::new(),
                        }
                    ));
                }
                Some(_) => {}
            }
        }

        findings
    }

    /// Fill the host layer from applicable bundles, then schema defaults.
    ///
    /// Workload values suppress anchored bundles, but land only after their
    /// grant has been checked against this host layer. Pending and withheld
    /// secret keys count as set so a fallback cannot replace them.
    fn apply_defaults(
        &self,
        binding: &str,
        resolved: &mut Config,
        workload: &Config,
        schema: &BindingSchema,
        pending: &BTreeSet<String>,
    ) {
        let is_set = |resolved: &Config, key: &str| {
            let canonical = schema.canonical(key);
            lookup(resolved, key, schema).is_some()
                || pending.contains(&canonical)
                || self.withheld.contains(&canonical)
        };
        let overrides_anchor = |resolved: &Config, key: &str| {
            lookup(workload, key, schema).is_some() || is_set(resolved, key)
        };
        for bundle in &self.default_bundles {
            if let Some(key) = bundle
                .unless_any
                .iter()
                .find(|key| overrides_anchor(resolved, key))
            {
                debug!(
                    plugin_id = %self.plugin_id,
                    binding = describe_binding(binding),
                    anchor = %bundle.anchor,
                    key = %key,
                    "`{key}` was set, so a default bundle excluding it was not applied"
                );
                continue;
            }
            if overrides_anchor(resolved, &bundle.anchor) {
                debug!(
                    plugin_id = %self.plugin_id,
                    binding = describe_binding(binding),
                    anchor = %bundle.anchor,
                    skipped = %bundle
                        .entries
                        .iter()
                        .map(|(k, _)| k.as_str())
                        .filter(|k| *k != bundle.anchor)
                        .collect::<Vec<_>>()
                        .join(", "),
                    "`{}` was set, so its default bundle was not applied",
                    bundle.anchor
                );
                continue;
            }
            for (key, value) in &bundle.entries {
                if !is_set(resolved, key) {
                    resolved.insert(key.clone(), value.clone());
                }
            }
        }
        for (key, value) in &schema.ceiling_defaults {
            if !is_set(resolved, key) {
                resolved.insert(key.clone(), value.clone());
            }
        }
    }

    /// Every named binding with the base layered underneath — what a plugin's
    /// own parser checks at startup so a bad declaration fails the host rather
    /// than the first call that needs it.
    ///
    /// The base alone is not included: it is not required to be a complete
    /// configuration on its own, since under [`WorkloadConfigPolicy::Allow`] a
    /// workload supplies the rest.
    ///
    /// Default bundles are applied, unlike in [`Self::host_layer`]. A named
    /// binding that sets no `servers` inherits the host's address at resolve
    /// time and is complete when the plugin actually sees it, so validating
    /// the layer without the bundle refuses the ordinary case: a second
    /// binding on the same cluster, declared only to carry a narrower grant.
    ///
    /// A key still waiting on a plugin secret is absent from its layer and
    /// listed beside it, by the schema's identity for it; a plugin checks
    /// whatever it can without the value, and the host checks the filled layer
    /// again when a workload binds it. A default bundle whose anchor is pending
    /// is not applied, since the bind will not apply it either.
    pub fn host_layers<'a>(
        &'a self,
        schema: &'a BindingSchema,
    ) -> impl Iterator<Item = (&'a str, Config, BTreeSet<String>)> {
        self.bindings.keys().map(move |name| {
            let pending = self.pending_secret_keys(name, schema);
            let mut layer = self.host_layer_with(name, schema);
            self.apply_defaults(name, &mut layer, &Config::new(), schema, &pending);
            (name.as_str(), layer, pending)
        })
    }

    /// Withhold entry-level `key` from the workload being bound: its secret
    /// is not granted to that workload. The key stays out of every layer, yet
    /// counts as set, so no default bundle stands in for it.
    pub(crate) fn withhold(&mut self, key: &str, schema: &BindingSchema) {
        self.withheld.insert(schema.canonical(key));
    }

    /// The keys of binding `name`'s layer that still wait on a plugin secret,
    /// by the schema's identity for them: its own, and the entry's unless the
    /// binding sets that key itself.
    #[must_use]
    pub fn pending_secret_keys(&self, name: &str, schema: &BindingSchema) -> BTreeSet<String> {
        let own_config = self.bindings.get(name);
        let own_secrets = self.binding_secrets.get(name);
        let set_here = |key: &str| {
            let key = schema.canonical(key);
            own_config
                .into_iter()
                .flat_map(Config::keys)
                .chain(own_secrets.into_iter().flat_map(HashMap::keys))
                .any(|k| schema.canonical(k) == key)
        };
        self.base_secrets
            .keys()
            .filter(|key| !set_here(key))
            .chain(own_secrets.into_iter().flat_map(HashMap::keys))
            .map(|key| schema.canonical(key))
            .collect()
    }

    /// This set with only the bindings in `names`, for re-checking just the
    /// layers a bind filled.
    #[must_use]
    pub fn only_bindings(&self, names: &BTreeSet<String>) -> Self {
        let keep = |name: &String| names.contains(name);
        Self {
            plugin_id: self.plugin_id.clone(),
            base: self.base.clone(),
            bindings: self
                .bindings
                .iter()
                .filter(|(name, _)| keep(name))
                .map(|(name, config)| (name.clone(), config.clone()))
                .collect(),
            base_secrets: self.base_secrets.clone(),
            withheld: self.withheld.clone(),
            binding_secrets: self
                .binding_secrets
                .iter()
                .filter(|(name, _)| keep(name))
                .map(|(name, secrets)| (name.clone(), secrets.clone()))
                .collect(),
            declared_host_owned: self.declared_host_owned.clone(),
            workload_config: self.workload_config,
            default_bundles: self.default_bundles.clone(),
            allowed_hosts: Arc::clone(&self.allowed_hosts),
            allowed_ip_name_lookups: Arc::clone(&self.allowed_ip_name_lookups),
            allowed_host_loopback_ports: Arc::clone(&self.allowed_host_loopback_ports),
            egress_policy_declared: self.egress_policy_declared,
            tls_policy: self.tls_policy.clone(),
        }
    }

    /// Whether any key still waits on a plugin secret.
    pub fn has_plugin_secrets(&self) -> bool {
        !self.base_secrets.is_empty() || !self.binding_secrets.is_empty()
    }

    /// Every plugin secret the operator declared, with the binding it is
    /// declared on (`None` for the entry itself) and its config key.
    pub fn plugin_secrets(&self) -> impl Iterator<Item = (Option<&str>, &str, &PluginSecretRef)> {
        let base = self
            .base_secrets
            .iter()
            .map(|(key, r)| (None, key.as_str(), r));
        let named = self.binding_secrets.iter().flat_map(|(name, secrets)| {
            secrets
                .iter()
                .map(move |(key, r)| (Some(name.as_str()), key.as_str(), r))
        });
        base.chain(named)
    }

    /// This set with the plugin secrets of `bindings` (and of the entry
    /// itself) written into their layers, taking each value from `value`, and
    /// the named bindings whose layers changed, or `None` if nothing was
    /// written. `value` returning `None` drops an entry-level secret that no
    /// binding in use reads; one withheld from the workload is also marked with
    /// [`Self::withhold`]. Layers left out stay pending, and resolving a
    /// binding that reads one fails. Each value is written as a
    /// [`ConfigValue::Secret`], and stays one until the plugin reading it
    /// exposes it.
    ///
    /// # Errors
    ///
    /// Whatever `value` returns, or a value that is bytes rather than text,
    /// since config holds text.
    pub fn fill_plugin_secrets(
        mut self,
        bindings: &BTreeSet<String>,
        mut value: impl FnMut(
            Option<&str>,
            &str,
            &PluginSecretRef,
        ) -> anyhow::Result<Option<SecretValue>>,
    ) -> anyhow::Result<(Self, Option<BTreeSet<String>>)> {
        let mut changed = BTreeSet::new();
        let mut filled = false;
        for (key, r) in std::mem::take(&mut self.base_secrets) {
            if let Some(v) = value(None, &key, &r)? {
                self.base.insert(key, config_secret(v, &r)?);
                filled = true;
            }
        }
        if filled {
            changed.extend(
                self.bindings
                    .keys()
                    .filter(|name| bindings.contains(*name))
                    .cloned(),
            );
        }
        for (name, secrets) in std::mem::take(&mut self.binding_secrets) {
            if !bindings.contains(&name) {
                self.binding_secrets.insert(name, secrets);
                continue;
            }
            for (key, r) in secrets {
                if let Some(v) = value(Some(&name), &key, &r)? {
                    self.bindings
                        .entry(name.clone())
                        .or_default()
                        .insert(key, config_secret(v, &r)?);
                    filled = true;
                }
            }
            changed.insert(name);
        }
        Ok((self, filled.then_some(changed)))
    }

    /// The base layer on its own, for a plugin checking a key that is only
    /// wrong host-wide (one inbox prefix shared by every workload, say).
    #[must_use]
    pub fn base(&self) -> &Config {
        &self.base
    }

    /// Refuse a declaration that could never be read.
    ///
    /// Today that is one case: a binding named after its own plugin. A label
    /// equal to the plugin's id routes to the unnamed binding, so
    /// `bindings.<plugin-id>` is silently dead — the operator's keys sit there
    /// and nothing consults them. Symmetric with the empty-binding-name
    /// refusal, and worth having however the plugin-id routing axis is
    /// eventually spelled: a declaration that can never be read is wrong under
    /// any routing rule.
    ///
    /// # Errors
    ///
    /// Names the binding and where its keys belong instead.
    pub fn validate_declaration(&self) -> anyhow::Result<()> {
        if self.bindings.contains_key(&self.plugin_id) {
            anyhow::bail!(
                "`host.plugins` entry `{0}` declares a binding named `{0}`, which is \
                 unreachable: a label equal to the plugin's id routes to the unnamed binding, so \
                 this declaration would never be used. Move its keys to the entry's own \
                 `config`, or rename the binding",
                self.plugin_id
            )
        }
        Ok(())
    }

    /// Refuse any key the operator wrote that the plugin does not read, or two
    /// spellings of one key that disagree within the same layer.
    ///
    /// The operator's half of [`BindingSchema::reject_unknown_keys`], checked
    /// once at host startup rather than per workload. The unknown-key check is
    /// a no-op on an open schema; conflicting spellings are still rejected for
    /// every identity the schema declares.
    ///
    /// # Errors
    ///
    /// Names the entry or binding the invalid key was written on.
    pub fn reject_unknown_keys(&self, schema: &BindingSchema) -> anyhow::Result<()> {
        let entry = format!("`host.plugins` entry `{}`", self.plugin_id);
        reject_conflicting_spellings(&self.base, schema, &entry)?;
        reject_config_source_clashes(&self.base, &self.base_secrets, schema, &entry)?;
        schema
            .reject_unknown_key_names(self.base.keys().chain(self.base_secrets.keys()), &entry)?;
        let no_secrets = HashMap::new();
        for (name, config) in &self.bindings {
            let owner = format!("{entry} binding `{name}`");
            let secrets = self.binding_secrets.get(name).unwrap_or(&no_secrets);
            reject_conflicting_spellings(config, schema, &owner)?;
            reject_config_source_clashes(config, secrets, schema, &owner)?;
            schema.reject_unknown_key_names(config.keys().chain(secrets.keys()), &owner)?;
        }
        // `hostOwnedKeys` too: a typo there locks nothing, which is the inert
        // `deny` this check exists to catch.
        schema.reject_unknown_key_names(
            &self.declared_host_owned,
            &format!("`host.plugins` entry `{}` `hostOwnedKeys`", self.plugin_id),
        )
    }

    /// `; this host serves ...` for an error, or nothing when it serves none.
    fn describe_available(&self) -> String {
        let names: Vec<String> = self
            .named_binding_names()
            .map(|n| format!("`{n}`"))
            .collect();
        if names.is_empty() {
            return String::new();
        }
        format!("; it serves {}", names.join(", "))
    }

    /// The declared bindings a label can name: every one but the unnamed
    /// binding, which is the plain-import default route.
    pub(crate) fn named_binding_names(&self) -> impl Iterator<Item = &str> {
        self.binding_names().filter(|name| *name != UNNAMED_BINDING)
    }
}

/// `value` as a config secret, or an error naming where it came from.
fn config_secret(value: SecretValue, secret: &PluginSecretRef) -> anyhow::Result<ConfigValue> {
    anyhow::ensure!(
        value.expose().is_some(),
        "secret `{}`: plugin `{}` answered `{}` with bytes that are not UTF-8, and plugin config \
         holds text",
        secret.source,
        secret.plugin,
        secret.key
    );
    Ok(ConfigValue::Secret(value))
}

/// Refuse a layer that sets a key both in its config and from a plugin secret,
/// in any spelling the plugin reads it under. This checks configuration source
/// metadata and returns no values, like `validate_plugin_config_sources`.
fn reject_config_source_clashes(
    config: &Config,
    secrets: &HashMap<String, PluginSecretRef>,
    schema: &BindingSchema,
    owner: &str,
) -> anyhow::Result<()> {
    let mut clashes: Vec<(&str, &str, &str)> = secrets
        .iter()
        .filter_map(|(key, secret)| {
            let literal = config
                .keys()
                .find(|k| schema.canonical(k) == schema.canonical(key))?;
            Some((literal.as_str(), key.as_str(), secret.source.as_str()))
        })
        .collect();
    clashes.sort_unstable();
    if let Some((literal, key, source)) = clashes.first() {
        anyhow::bail!(
            "{owner} sets `{literal}` in its config and `{key}` from secret `{source}`; set it \
             in one place"
        )
    }
    Ok(())
}

/// Add one configuration layer in a stable order, collapsing every spelling
/// the schema identifies before the next layer is applied.
fn extend_layer(layer: &mut Config, entries: &Config, schema: &BindingSchema) {
    for (key, value) in entries {
        layer_insert(layer, key, value, schema);
    }
}

/// Refuse a single layer that gives two values to one key. Values are omitted
/// from the error because they may be credentials.
fn reject_conflicting_spellings(
    config: &Config,
    schema: &BindingSchema,
    owner: &str,
) -> anyhow::Result<()> {
    let mut seen: BTreeMap<String, (&str, &ConfigValue)> = BTreeMap::new();
    for (key, value) in config {
        if !schema.identifies(key) {
            continue;
        }
        let identity = schema.canonical(key);
        match seen.get(&identity) {
            Some((existing_key, existing_value)) if *existing_value != value => {
                anyhow::bail!(
                    "{owner} sets `{existing_key}` and `{key}`, which this plugin identifies as \
                     one key, to conflicting values; choose one spelling or make the values agree"
                )
            }
            Some(_) => {}
            None => {
                seen.insert(identity, (key, value));
            }
        }
    }
    Ok(())
}

/// Write `key` into `layer`, replacing whatever spelling of it is already
/// there.
///
/// Canonical only for keys the schema classifies. Two spellings of
/// `subject-allow` are one grant; two spellings of a key a guest chose are two
/// settings — the same rule [`PluginBindingSet::fold_workload_entries`] applies.
fn layer_insert(layer: &mut Config, key: &str, value: &ConfigValue, schema: &BindingSchema) {
    if schema.identifies(key) {
        let canonical = schema.canonical(key);
        layer.retain(|existing, _| schema.canonical(existing) != canonical);
    }
    layer.insert(key, value.clone());
}

/// Read `key` from `config` in any spelling the plugin reads it under.
fn lookup<'a>(config: &'a Config, key: &str, schema: &BindingSchema) -> Option<ConfigStr<'a>> {
    let key = schema.canonical(key);
    config
        .iter()
        .find(|(k, _)| schema.canonical(k) == key)
        .and_then(|(_, v)| v.as_config_str())
}

/// The first comma-separated element of `workload` the predicate refuses.
///
/// A courtesy, not a check: the whole value has already been refused. Naming
/// the offending element rather than the whole list is what turns a policy
/// error into an edit. `None` when the value is not a list, or when no single
/// element is individually refused — the refusal then stands on its own.
/// Never part of a secret.
fn first_widening_element(
    key: &str,
    host: &str,
    workload: ConfigStr<'_>,
    narrows: NarrowsFn<'_>,
) -> Option<String> {
    if workload.is_secret() {
        return None;
    }
    let elements: Vec<&str> = workload
        .expose()
        .split(',')
        .map(str::trim)
        .filter(|e| !e.is_empty())
        .collect();
    if elements.len() < 2 {
        return None;
    }
    elements
        .into_iter()
        .find(|element| !narrows(key, host, element))
        .map(str::to_string)
}

/// The binding an `(implements ..)` label names on `plugin_id`, or `None` for
/// the unnamed binding.
///
/// A label equal to the plugin's own id is how a workload routes directly to
/// a plugin rather than naming a backend, so it reads as unnamed. Every place
/// that turns a label into a binding — config resolution, the engine's
/// per-package binding count, a plugin's own linker wiring — goes through
/// this so they agree.
#[must_use]
pub fn binding_of<'a>(plugin_id: &str, label: Option<&'a str>) -> Option<&'a str> {
    label.filter(|name| *name != plugin_id)
}

/// How a binding reads in an error message.
pub fn describe_binding(binding: &str) -> &str {
    if binding == UNNAMED_BINDING {
        "<unnamed>"
    } else {
        binding
    }
}

/// Every operator-declared [`PluginBindingSet`], by plugin id.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PluginBindings {
    plugins: BTreeMap<String, PluginBindingSet>,
    /// What a plugin with no entry at all resolves under.
    ///
    /// Not derivable from the entries: a front end's default is a statement
    /// about the whole host, and the plugins an operator wrote nothing for are
    /// exactly the ones it has to cover. `wash dev` defaults to `allow` so a
    /// project manifest stays self-contained, and without this a plugin absent
    /// from `dev.plugins` would still resolve under the field default of
    /// `deny`.
    undeclared: WorkloadConfigPolicy,
    /// The plugin-backed `secrets:` entries a workload's own interfaces may
    /// name.
    secret_catalog: BTreeMap<CatalogName, crate::config_source::PluginSecretSource>,
}

impl PluginBindings {
    /// A catalog with nothing declared: every plugin resolves passthrough.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Declare `set` for the plugin it names, replacing any earlier entry.
    #[must_use]
    pub fn with_plugin(mut self, set: PluginBindingSet) -> Self {
        self.plugins.insert(set.plugin_id.clone(), set);
        self
    }

    /// Whether nothing is declared.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.plugins.is_empty()
    }

    /// The plugin ids something is declared for, sorted.
    pub fn plugin_ids(&self) -> impl Iterator<Item = &str> {
        self.plugins.keys().map(String::as_str)
    }

    /// Serve these plugin-backed `secrets:` entries to the workloads they
    /// grant, by the name an interface's [`PluginSecretFrom`] uses.
    ///
    /// [`PluginSecretFrom`]: crate::plugin::PluginSecretFrom
    #[must_use]
    pub fn with_secret_catalog(
        mut self,
        catalog: impl IntoIterator<Item = (CatalogName, crate::config_source::PluginSecretSource)>,
    ) -> Self {
        self.secret_catalog = catalog.into_iter().collect();
        self
    }

    /// The plugin-backed `secrets:` entries a workload may name.
    pub fn secret_catalog(
        &self,
    ) -> &BTreeMap<CatalogName, crate::config_source::PluginSecretSource> {
        &self.secret_catalog
    }

    /// Whether `name` is referenced by any non-`wasmcloud-secrets` host plugin
    /// entry or binding. Such entries belong to host plugins and cannot be
    /// referenced by a workload's `pluginSecretFrom`.
    pub(crate) fn is_plugin_reserved_secret(&self, name: &CatalogName) -> bool {
        self.plugins.iter().any(|(plugin_id, set)| {
            plugin_id != crate::plugin::wasmcloud_secrets::WASMCLOUD_SECRETS_ID
                && set
                    .plugin_secrets()
                    .any(|(_, _, secret)| secret.source == *name)
        })
    }

    /// The policy a plugin nobody declared an entry for resolves under.
    ///
    /// Applies to every set [`PluginBindings::for_plugin`] hands back, so a
    /// front end's default reaches every plugin rather than only the ones
    /// named in config.
    #[must_use]
    pub fn with_default_workload_config(mut self, policy: WorkloadConfigPolicy) -> Self {
        self.undeclared = policy;
        self
    }

    /// The declaration for `plugin_id`: whatever the operator wrote, or an
    /// empty one under the default policy.
    ///
    /// Always carries `plugin_id`, declared or not: the id is what an
    /// `(implements ..)` label is matched against to route it to the unnamed
    /// binding, and the plugin makes that same comparison against its own id.
    /// A set under the wrong id splits one binding in two.
    ///
    /// Owned, so a front end can layer flag-derived defaults on top and put
    /// the result back with [`PluginBindings::with_plugin`].
    #[must_use]
    pub fn for_plugin(&self, plugin_id: &str) -> PluginBindingSet {
        self.plugins.get(plugin_id).cloned().unwrap_or_else(|| {
            PluginBindingSet::new(plugin_id).with_workload_config(self.undeclared)
        })
    }

    /// Two conditions, and only one of them should stop a host from starting —
    /// see [`crate::plugin::KNOWN_PLUGIN_IDS`]. An id nobody has heard of is a
    /// typo, possibly shadowing the plugin the operator meant to constrain. An
    /// id this build did not compile in is a chart/binary skew: nothing can
    /// bind the plugin either, so the declaration is inert in both directions
    /// and refusing to boot turns a skew into an outage.
    ///
    /// # Errors
    ///
    /// Names every declared id absent from [`crate::plugin::KNOWN_PLUGIN_IDS`],
    /// with the nearest registered id suggested where there is one.
    pub fn validate_against(&self, registered: &[&str]) -> anyhow::Result<()> {
        let mut unknown: Vec<String> = Vec::new();
        for id in self.plugin_ids() {
            if registered.contains(&id) {
                continue;
            }
            if crate::plugin::KNOWN_PLUGIN_IDS.contains(&id) {
                warn!(
                    plugin_id = %id,
                    "`host.plugins` entry names a plugin this host was not built with; its \
                     declaration is ignored"
                );
                continue;
            }
            let nearest = registered
                .iter()
                .chain(crate::plugin::KNOWN_PLUGIN_IDS.iter())
                .find(|known| within_one_edit(id, known));
            unknown.push(match nearest {
                Some(near) => format!("`{id}` (did you mean `{near}`?)"),
                None => format!("`{id}`"),
            });
        }
        if unknown.is_empty() {
            return Ok(());
        }
        let mut known: Vec<&str> = registered.to_vec();
        known.sort_unstable();
        anyhow::bail!(
            "`host.plugins` declares {}, which names no known plugin. Registered plugins: {}",
            unknown.join(", "),
            known.join(", "),
        )
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    #[test]
    fn a_set_excluding_key_skips_its_bundle() {
        let set = PluginBindingSet::new("test")
            .with_workload_config(WorkloadConfigPolicy::Allow)
            .with_default_bundle_unless_any(
                "servers",
                [("servers", "nats://data:4222"), ("tls-cert", "/host.crt")],
                ["username", "token"],
            )
            .with_default_bundle("servers", [("servers", "nats://data:4222")]);
        let schema = BindingSchema::empty();
        let resolved = set
            .resolve("", &map(&[]), &schema, never_narrows())
            .unwrap();
        assert_eq!(resolved["tls-cert"], "/host.crt");
        for workload in [map(&[("UserName", "tenant")]), map(&[("token", "")])] {
            let resolved = set
                .resolve("", &workload, &schema, never_narrows())
                .unwrap();
            assert_eq!(resolved["servers"], "nats://data:4222");
            assert!(!resolved.contains_key("tls-cert"));
        }
    }

    #[test]
    fn a_pending_or_withheld_excluding_key_skips_its_bundle() {
        let bundled = |set: PluginBindingSet| {
            set.with_default_bundle_unless_any(
                "servers",
                [("servers", "nats://data:4222"), ("tls-cert", "/host.crt")],
                ["token"],
            )
        };
        let schema = BindingSchema::empty();
        let pending = bundled(
            PluginBindingSet::new("test")
                .with_binding("tenant", Config::new())
                .with_binding_secrets(
                    "tenant",
                    HashMap::from([(
                        "token".to_string(),
                        PluginSecretRef {
                            source: "tenant".into(),
                            plugin: "vault".into(),
                            key: "token".into(),
                            grant: crate::plugin::WorkloadGrant::All,
                        },
                    )]),
                ),
        );
        let (_, layer, _) = pending.host_layers(&schema).next().unwrap();
        assert!(!layer.contains_key("tls-cert"));

        let mut withheld = bundled(PluginBindingSet::new("test"));
        withheld.withhold("token", &schema);
        let resolved = withheld
            .resolve("", &Config::new(), &schema, never_narrows())
            .unwrap();
        assert!(!resolved.contains_key("tls-cert"));
    }

    fn map(pairs: &[(&str, &str)]) -> Config {
        pairs.iter().copied().collect()
    }

    fn iface(name: Option<&str>, config: &[(&str, &str)]) -> WitInterface {
        WitInterface {
            namespace: "wasmcloud".into(),
            package: "nats".into(),
            interfaces: ["core"].into_iter().map(str::to_string).collect(),
            config: map(config),
            name: name.map(str::to_string),
            ..Default::default()
        }
    }

    /// A closed schema in the shape the NATS plugin will declare: connection and
    /// grant keys owned by the host, the rest named so a typo is caught.
    fn nats_schema() -> BindingSchema {
        BindingSchema::with_host_owned_keys([
            "servers",
            "creds",
            "inbox-prefix",
            "jetstream-domain",
        ])
        .and_host_ceiling_keys(["subject-allow", "stream-allow"])
        .and_workload_owned_keys(["ack-mode", "core-subscriptions"])
    }

    /// A containment predicate over comma-separated prefixes, standing in for a
    /// plugin's own: `orders.received` is inside `orders.>`.
    fn prefix_narrows() -> NarrowsFn<'static> {
        fn split(s: &str) -> Vec<&str> {
            s.split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect()
        }
        &|_key: &str, host: &str, workload: &str| {
            let ceiling = split(host);
            split(workload).into_iter().all(|w| {
                ceiling
                    .iter()
                    .any(|c| *c == w || c.strip_suffix('>').is_some_and(|p| w.starts_with(p)))
            })
        }
    }

    #[test]
    fn undeclared_plugin_resolves_passthrough_under_the_deny_default() {
        // What makes `Deny` safe as the default: nothing declared means no keys
        // owned, no names claimed, and no schema to check, so a host whose
        // operator wrote no `host.plugins` behaves exactly as before.
        let bindings = PluginBindings::new();
        let set = bindings.for_plugin("wasmcloud-nats");
        assert_eq!(set.workload_config(), WorkloadConfigPolicy::Deny);

        let interfaces: HashSet<_> = [
            iface(None, &[("servers", "nats://guest:4222")]),
            iface(Some("some-label"), &[("bucket", "cache")]),
        ]
        .into();

        let resolved = set
            .resolve_by_name(&interfaces, &BindingSchema::empty(), never_narrows())
            .unwrap();
        assert_eq!(resolved[""]["servers"], "nats://guest:4222");
        assert_eq!(resolved["some-label"]["bucket"], "cache");
        assert_eq!(set.apply_resolved(&interfaces, &resolved), interfaces);
    }

    #[test]
    fn deny_claims_no_names_until_the_operator_declares_one() {
        // An operator who declared only host-wide config has not said "these are
        // the bindings I serve", so a label still routes; one who declared a
        // binding has, so an unlisted label is refused.
        let quiet = PluginBindingSet::new("kv").with_base(map(&[("url", "redis://host:6379")]));
        let resolved = quiet
            .resolve(
                "sessions",
                &crate::wit::Config::new(),
                &BindingSchema::empty(),
                never_narrows(),
            )
            .unwrap();
        assert_eq!(resolved["url"], "redis://host:6379");

        let spoken = quiet.clone().with_binding("cache", map(&[("bucket", "c")]));
        assert!(
            spoken
                .resolve(
                    "sessions",
                    &crate::wit::Config::new(),
                    &BindingSchema::empty(),
                    never_narrows()
                )
                .is_err()
        );
    }

    #[test]
    fn a_closed_schema_refuses_an_unknown_key_and_suggests_the_near_miss() {
        // The check that keeps the lists honest: a key the plugin does not read
        // is a typo or a stale doc, and silently ignoring it leaves a grant
        // configured as if nothing had been written.
        let schema = nats_schema();
        let set =
            PluginBindingSet::new("wasmcloud-nats").with_binding("orders", Default::default());

        let err = set
            .resolve(
                "orders",
                &map(&[("subject-alow", "orders.>")]),
                &schema,
                never_narrows(),
            )
            .unwrap_err()
            .to_string();
        assert!(err.contains("`subject-alow`"), "got: {err}");
        assert!(err.contains("did you mean `subject-allow`"), "got: {err}");

        // A key with no near miss is still refused, just without a suggestion.
        let err = set
            .resolve(
                "orders",
                &map(&[("totally-made-up", "1")]),
                &schema,
                never_narrows(),
            )
            .unwrap_err()
            .to_string();
        assert!(err.contains("`totally-made-up`"), "got: {err}");
        assert!(!err.contains("did you mean"), "got: {err}");
    }

    #[test]
    fn an_open_schema_still_passes_unknown_keys_through() {
        // A plugin that names only its host-owned keys has not claimed to have
        // listed everything it reads, so nothing is refused as unknown.
        let open = BindingSchema::with_host_owned_keys(["servers"]);
        assert!(!open.is_closed());

        let set = PluginBindingSet::new("p").with_workload_config(WorkloadConfigPolicy::Allow);
        let resolved = set
            .resolve(
                "",
                &map(&[("anything-at-all", "1")]),
                &open,
                never_narrows(),
            )
            .unwrap();
        assert_eq!(resolved["anything-at-all"], "1");
    }

    #[test]
    fn an_operators_own_typo_is_refused_at_startup() {
        let set = PluginBindingSet::new("wasmcloud-nats")
            .with_base(map(&[("server", "nats://host:4222")]))
            .with_binding("orders", map(&[("stream-alow", "ORDERS")]));

        let err = set
            .reject_unknown_keys(&nats_schema())
            .unwrap_err()
            .to_string();
        assert!(err.contains("`server`"), "got: {err}");
        assert!(err.contains("did you mean `servers`"), "got: {err}");

        set.reject_unknown_keys(&BindingSchema::empty()).unwrap();
    }

    #[test]
    fn allow_layers_workload_over_the_operator() {
        let set = PluginBindingSet::new("wasmcloud-nats")
            .with_base(map(&[
                ("servers", "nats://host:4222"),
                ("creds", "/h.creds"),
            ]))
            .with_binding("orders", map(&[("subject-allow", "orders.>")]))
            .with_workload_config(WorkloadConfigPolicy::Allow);

        let resolved = set
            .resolve(
                "orders",
                &map(&[("servers", "nats://guest:4222"), ("ack-mode", "manual")]),
                &nats_schema(),
                never_narrows(),
            )
            .unwrap();

        assert_eq!(resolved.get("servers").unwrap(), "nats://guest:4222");
        assert_eq!(resolved.get("creds").unwrap(), "/h.creds");
        assert_eq!(resolved.get("subject-allow").unwrap(), "orders.>");
        assert_eq!(resolved.get("ack-mode").unwrap(), "manual");
    }

    #[test]
    fn a_workload_key_replaces_the_operators_other_spelling() {
        // Not both spellings side by side: one key stays one key, whichever way
        // each side wrote it.
        let set = PluginBindingSet::new("p")
            .with_base(map(&[("ack_mode", "auto")]))
            .with_workload_config(WorkloadConfigPolicy::Allow);
        let resolved = set
            .resolve(
                "",
                &map(&[("ack-mode", "manual")]),
                &nats_schema(),
                never_narrows(),
            )
            .unwrap();
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved.get("ack-mode").unwrap(), "manual");

        // And not for a key the plugin does not classify: there the two
        // spellings are two settings the guest chose, and collapsing them would
        // drop one.
        let open = PluginBindingSet::new("wasi-config")
            .with_base(map(&[("LOG_LEVEL", "info")]))
            .with_workload_config(WorkloadConfigPolicy::Allow);
        let resolved = open
            .resolve(
                "",
                &map(&[("log-level", "debug")]),
                &BindingSchema::empty(),
                never_narrows(),
            )
            .unwrap();
        assert_eq!(resolved["LOG_LEVEL"], "info");
        assert_eq!(resolved["log-level"], "debug");
    }

    /// The operator's own two layers, same rule: a base and a binding that
    /// spell one classified key differently are one key, not two.
    #[test]
    fn the_operators_layers_collapse_one_key_written_two_ways() {
        let set = PluginBindingSet::new("wasmcloud-nats")
            .with_base(map(&[("Subject_Allow", "orders.>")]))
            .with_binding("eu", map(&[("subject-allow", "orders.eu.>")]));

        let layer = set.host_layer_with("eu", &nats_schema());
        assert_eq!(layer.len(), 1, "one grant, not two: {layer:?}");
        assert_eq!(layer["subject-allow"], "orders.eu.>");

        // The plugin's reader accepts either spelling, so an operator who only
        // ever writes one is unaffected either way.
        assert_eq!(
            set.host_layer_with("", &nats_schema())["Subject_Allow"],
            "orders.>"
        );
    }

    #[test]
    fn deny_refuses_a_host_owned_key_in_either_spelling() {
        let set = PluginBindingSet::new("wasmcloud-nats")
            .with_binding("orders", map(&[("subject-allow", "orders.>")]))
            .with_workload_config(WorkloadConfigPolicy::Deny);

        // `servers` is the host's outright: an address has no "less".
        for spelling in ["servers", "SERVERS", "Servers"] {
            let err = set
                .resolve(
                    "orders",
                    &map(&[(spelling, "nats://elsewhere:4222")]),
                    &nats_schema(),
                    never_narrows(),
                )
                .unwrap_err()
                .to_string();
            assert!(err.contains(spelling), "got: {err}");
            assert!(err.contains("belong to the operator"), "got: {err}");
        }

        // A grant is a ceiling, so the refusal is about widening rather than
        // about touching the key — and `_` is the same key as `-`.
        for spelling in ["subject-allow", "subject_allow"] {
            let err = set
                .resolve(
                    "orders",
                    &map(&[(spelling, ">")]),
                    &nats_schema(),
                    never_narrows(),
                )
                .unwrap_err()
                .to_string();
            assert!(err.contains(spelling), "got: {err}");
            assert!(err.contains("never widen one"), "got: {err}");
        }
    }

    #[test]
    fn deny_leaves_workload_owned_keys_alone() {
        let set = PluginBindingSet::new("wasmcloud-nats")
            .with_base(map(&[("servers", "nats://host:4222")]))
            .with_binding("orders", map(&[("subject-allow", "orders.>")]))
            .with_workload_config(WorkloadConfigPolicy::Deny);

        let resolved = set
            .resolve(
                "orders",
                &map(&[("core-subscriptions", "orders.received")]),
                &nats_schema(),
                never_narrows(),
            )
            .unwrap();
        assert_eq!(resolved.get("servers").unwrap(), "nats://host:4222");
        assert_eq!(resolved.get("subject-allow").unwrap(), "orders.>");
        assert_eq!(
            resolved.get("core-subscriptions").unwrap(),
            "orders.received"
        );
    }

    #[test]
    fn deny_refuses_an_undeclared_binding_name_and_lists_what_is_served() {
        let set = PluginBindingSet::new("wasmcloud-nats")
            .with_binding("orders", map(&[("subject-allow", "orders.>")]))
            .with_workload_config(WorkloadConfigPolicy::Deny);

        let err = set
            .resolve(
                "shipping",
                &crate::wit::Config::new(),
                &nats_schema(),
                never_narrows(),
            )
            .unwrap_err()
            .to_string();
        assert!(err.contains("`shipping`"), "got: {err}");
        assert!(err.contains("it serves `orders`"), "got: {err}");
    }

    fn assert_unnamed_restriction(
        plugin: &str,
        base: Config,
        restriction: Config,
        schema: BindingSchema,
    ) {
        for policy in [WorkloadConfigPolicy::Deny, WorkloadConfigPolicy::Warn] {
            let set = PluginBindingSet::new(plugin)
                .with_base(base.clone())
                .with_binding(UNNAMED_BINDING, restriction.clone())
                .with_workload_config(policy);
            let host_layer = set.host_layer_with("x", &schema);
            let findings = set.findings("x", &Config::new(), &host_layer, &schema, never_narrows());
            assert_eq!(findings.len(), 1, "{plugin}: {findings:?}");
            assert!(findings[0].contains("<unnamed>"), "{findings:?}");
            assert!(findings[0].contains("carries restrictions"), "{findings:?}");
            assert!(!findings[0].contains("``"), "{findings:?}");
            let result = set.resolve("x", &Config::new(), &schema, never_narrows());
            assert_eq!(result.is_err(), policy == WorkloadConfigPolicy::Deny);
            assert!(
                set.resolve("", &Config::new(), &schema, never_narrows())
                    .is_ok()
            );
            assert!(
                set.clone()
                    .with_binding("x", Config::new())
                    .resolve("x", &Config::new(), &schema, never_narrows())
                    .is_ok()
            );
            assert!(
                set.with_workload_config(WorkloadConfigPolicy::Allow)
                    .resolve("x", &Config::new(), &schema, never_narrows())
                    .is_ok()
            );
        }
    }

    #[cfg(feature = "wasm_component_model_implements")]
    #[test]
    fn unnamed_keyvalue_prefix_closes_labels() {
        use crate::plugin::multiplex::{KEYVALUE_HOST_OWNED_KEYS, backend_binding_schema};
        assert_unnamed_restriction(
            "wasi-keyvalue-multiplexed",
            map(&[("backend", "redis"), ("url", "redis://shared:6379")]),
            map(&[("prefix", "tenant-a:")]),
            backend_binding_schema(KEYVALUE_HOST_OWNED_KEYS),
        );
    }

    #[cfg(feature = "wasm_component_model_implements")]
    #[test]
    fn unnamed_blobstore_root_closes_labels() {
        use crate::plugin::multiplex::{BLOBSTORE_HOST_OWNED_KEYS, backend_binding_schema};
        assert_unnamed_restriction(
            "wasi-blobstore-multiplexed",
            map(&[("backend", "filesystem"), ("root", "/data")]),
            map(&[("root", "/data/tenant-a")]),
            backend_binding_schema(BLOBSTORE_HOST_OWNED_KEYS),
        );
    }

    #[test]
    fn unnamed_nats_subject_grant_closes_labels() {
        assert_unnamed_restriction(
            "wasmcloud-nats",
            map(&[("servers", "nats://host:4222")]),
            map(&[("subject-allow", "plain.>")]),
            nats_schema(),
        );
    }

    #[test]
    fn pending_unnamed_secrets_close_labels() {
        let set = PluginBindingSet::new("custom")
            .with_binding("", Config::new())
            .with_binding_secrets(
                "",
                HashMap::from([(
                    "prefix".to_string(),
                    PluginSecretRef {
                        source: "tenant".into(),
                        plugin: "vault".into(),
                        key: "prefix".into(),
                        grant: crate::plugin::WorkloadGrant::All,
                    },
                )]),
            );
        let err = set
            .resolve(
                "x",
                &Config::new(),
                &BindingSchema::empty(),
                never_narrows(),
            )
            .unwrap_err()
            .to_string();
        assert!(err.contains("carries restrictions"), "got: {err}");
    }

    #[test]
    fn unnamed_layer_changes_close_labels_even_without_a_schema() {
        for defaults in [
            map(&[("timeout", "20")]),
            map(&[("other", "value")]),
            map(&[("Timeout", "10")]),
        ] {
            let set = PluginBindingSet::new("custom")
                .with_base(map(&[("timeout", "10")]))
                .with_binding(UNNAMED_BINDING, defaults);
            assert!(
                set.resolve(
                    "x",
                    &Config::new(),
                    &BindingSchema::empty(),
                    never_narrows()
                )
                .is_err()
            );
        }
    }

    #[test]
    fn unnamed_host_keys_close_labels_even_when_repeating_the_base() {
        let schema = nats_schema().and_aliases([("servers", "url")]);
        for key in ["url", "Subject_Allow", "ack-mode"] {
            let set = PluginBindingSet::new("wasmcloud-nats")
                .with_base(map(&[
                    ("servers", "nats://host:4222"),
                    ("subject-allow", "plain.>"),
                    ("ack-mode", "explicit"),
                ]))
                .with_binding(
                    UNNAMED_BINDING,
                    map(&[(
                        key,
                        match key {
                            "url" => "nats://host:4222",
                            "ack-mode" => "explicit",
                            _ => "plain.>",
                        },
                    )]),
                )
                .with_host_owned_keys(["ack-mode"]);
            assert!(
                set.resolve("x", &Config::new(), &schema, never_narrows())
                    .is_err()
            );
        }
    }

    #[test]
    fn deny_nonrestricting_unnamed_binding_leaves_labels_open() {
        for defaults in [Config::new(), map(&[("Ack_Mode", "explicit")])] {
            let set = PluginBindingSet::new("wasmcloud-nats")
                .with_base(map(&[
                    ("servers", "nats://host:4222"),
                    ("ack-mode", "explicit"),
                ]))
                .with_binding(UNNAMED_BINDING, defaults)
                .with_workload_config(WorkloadConfigPolicy::Deny);
            let resolved = set
                .resolve("shipping", &Config::new(), &nats_schema(), never_narrows())
                .unwrap();
            assert_eq!(resolved["ack-mode"], "explicit");
        }
    }

    /// Beside named bindings the refusal lists the declared labels without
    /// representing the unnamed binding as an empty name.
    #[test]
    fn deny_refusal_beside_the_unnamed_binding_lists_only_named_bindings() {
        let set = PluginBindingSet::new("wasmcloud-nats")
            .with_binding(UNNAMED_BINDING, map(&[("subject-allow", "plain.>")]))
            .with_binding("a", map(&[("subject-allow", "a.>")]))
            .with_workload_config(WorkloadConfigPolicy::Deny);

        let err = set
            .resolve(
                "b",
                &crate::wit::Config::new(),
                &nats_schema(),
                never_narrows(),
            )
            .unwrap_err()
            .to_string();
        assert!(err.contains("`b`"), "got: {err}");
        assert!(err.contains("it serves `a` and"), "got: {err}");
        assert!(
            !err.contains("``"),
            "the unnamed binding leaked into: {err}"
        );
    }

    #[test]
    fn deny_still_serves_the_unnamed_binding() {
        let set = PluginBindingSet::new("wasmcloud-nats")
            .with_base(map(&[("servers", "nats://host:4222")]))
            .with_workload_config(WorkloadConfigPolicy::Deny);
        let resolved = set
            .resolve(
                "",
                &crate::wit::Config::new(),
                &nats_schema(),
                never_narrows(),
            )
            .unwrap();
        assert_eq!(resolved.get("servers").unwrap(), "nats://host:4222");
    }

    #[test]
    fn effective_host_owned_is_the_union_of_both_sources() {
        let set = PluginBindingSet::new("wasmcloud-nats")
            .with_base(map(&[("jetstream-domain", "hub")]))
            .with_binding("orders", map(&[("stream_allow", "ORDERS")]))
            .with_host_owned_keys(["inbox-prefix"]);

        let owned = set.effective_host_owned(&nats_schema());
        // compiled in
        assert!(owned.contains("servers"));
        assert!(owned.contains("subject-allow"));
        // declared unset
        assert!(owned.contains("inbox-prefix"));
        // actually set, canonicalized from the base and from a binding
        assert!(owned.contains("jetstream-domain"));
        assert!(owned.contains("stream-allow"));
        assert!(!owned.contains("ack-mode"));
    }

    #[test]
    fn an_unset_compiled_in_key_is_still_refused_under_deny() {
        // The whole point of `binding_schema`: a grant nobody declared resolves
        // to empty rather than to whatever the manifest wrote.
        let set = PluginBindingSet::new("wasmcloud-nats")
            .with_workload_config(WorkloadConfigPolicy::Deny);
        let err = set
            .resolve(
                "",
                &map(&[("subject-allow", ">")]),
                &nats_schema(),
                prefix_narrows(),
            )
            .unwrap_err()
            .to_string();
        assert!(err.contains("declares no ceiling"), "got: {err}");
    }

    #[test]
    fn default_ceilings_are_checked_before_workload_narrowing() {
        let schema = BindingSchema::empty()
            .and_host_ceiling_defaults([("storage", "file")])
            .and_aliases([("storage", "storage-kind")]);
        let set = PluginBindingSet::new("example").with_workload_config(WorkloadConfigPolicy::Deny);
        let equal: NarrowsFn<'_> = &|_, host, workload| host == workload;

        let inherited = set.resolve("", &Config::new(), &schema, equal).unwrap();
        assert_eq!(inherited["storage"], "file");
        let explicit = set
            .resolve("", &map(&[("STORAGE_KIND", "file")]), &schema, equal)
            .unwrap();
        assert_eq!(
            lookup(&explicit, "storage", &schema).unwrap().expose(),
            "file"
        );
        assert!(
            set.resolve("", &map(&[("storage", "memory")]), &schema, equal)
                .is_err()
        );

        let declared = set
            .with_base(map(&[("storage-kind", "memory")]))
            .with_binding("disk", map(&[("STORAGE", "file")]));
        let base = declared
            .resolve("", &Config::new(), &schema, equal)
            .unwrap();
        assert_eq!(
            lookup(&base, "storage", &schema).unwrap().expose(),
            "memory"
        );
        assert!(
            declared
                .resolve("", &map(&[("storage", "file")]), &schema, equal)
                .is_err()
        );
        let named = declared
            .resolve("disk", &Config::new(), &schema, equal)
            .unwrap();
        assert_eq!(lookup(&named, "storage", &schema).unwrap().expose(), "file");
    }

    #[test]
    fn operator_bundles_precede_schema_ceilings() {
        let schema = BindingSchema::with_host_owned_keys(["servers", "tls-ca"])
            .and_host_ceiling_defaults([("storage", "file")]);
        let set = PluginBindingSet::new("example")
            .with_workload_config(WorkloadConfigPolicy::Deny)
            .with_binding("inherited", Config::new())
            .with_default_bundle(
                "servers",
                [
                    ("servers", "nats://host:4222"),
                    ("tls-ca", "/host-ca.crt"),
                    ("storage", "memory"),
                ],
            );
        let equal: NarrowsFn<'_> = &|_, host, workload| host == workload;

        let inherited = set.resolve("", &Config::new(), &schema, equal).unwrap();
        assert_eq!(inherited["storage"], "memory");
        let (_, startup, _) = set.host_layers(&schema).next().unwrap();
        assert_eq!(startup["storage"], "memory");
        assert!(
            set.resolve("", &map(&[("storage", "file")]), &schema, equal)
                .is_err()
        );
        assert!(
            set.resolve("", &map(&[("storage", "memory")]), &schema, equal)
                .is_ok()
        );

        let elsewhere = set
            .with_workload_config(WorkloadConfigPolicy::Allow)
            .resolve(
                "",
                &map(&[("servers", "nats://elsewhere:4222")]),
                &schema,
                equal,
            )
            .unwrap();
        assert_eq!(elsewhere["servers"], "nats://elsewhere:4222");
        assert_eq!(elsewhere["storage"], "file");
        assert!(!elsewhere.contains_key("tls-ca"));

        let anchored = PluginBindingSet::new("example")
            .with_default_bundle("storage", [("storage", "memory")])
            .resolve("", &Config::new(), &schema, equal)
            .unwrap();
        assert_eq!(anchored["storage"], "memory");
    }

    #[test]
    fn a_label_matching_the_plugin_id_routes_to_the_unnamed_binding() {
        // `(implements wasmcloud-nats)` is plugin-id routing, not a backend
        // name, so it takes the base config rather than being refused as
        // undeclared.
        let set = PluginBindingSet::new("wasmcloud-nats")
            .with_base(map(&[("servers", "nats://host:4222")]))
            .with_workload_config(WorkloadConfigPolicy::Deny);

        let interfaces: HashSet<_> = [iface(Some("wasmcloud-nats"), &[])].into();
        let resolved = set
            .resolve_by_name(&interfaces, &nats_schema(), never_narrows())
            .unwrap();
        assert_eq!(resolved[UNNAMED_BINDING]["servers"], "nats://host:4222");
    }

    #[test]
    fn a_plugin_id_label_routes_the_same_way_with_nothing_declared() {
        // The plugin matches the label against its own id whether or not an
        // operator wrote an entry, so an undeclared plugin's set has to carry
        // the id too. Split in two here, the plugin still reads them as one
        // binding and takes whichever half it reaches first.
        let set = PluginBindings::new()
            .with_default_workload_config(WorkloadConfigPolicy::Allow)
            .for_plugin("wasmcloud-nats");
        assert_eq!(set.plugin_id(), "wasmcloud-nats");

        let interfaces: HashSet<_> = [
            iface(None, &[("servers", "nats://host:4222")]),
            iface(
                Some("wasmcloud-nats"),
                &[("core-subscriptions", "orders.new")],
            ),
        ]
        .into();
        let resolved = set
            .resolve_by_name(&interfaces, &nats_schema(), never_narrows())
            .unwrap();

        assert_eq!(
            resolved.keys().collect::<Vec<_>>(),
            [UNNAMED_BINDING],
            "one binding, however the manifest split it: {resolved:?}"
        );
        assert_eq!(resolved[UNNAMED_BINDING]["servers"], "nats://host:4222");
        assert_eq!(
            resolved[UNNAMED_BINDING]["core-subscriptions"],
            "orders.new"
        );
    }

    #[test]
    fn resolve_by_name_resolves_each_label_against_its_own_binding() {
        let set = PluginBindingSet::new("wasmcloud-nats")
            .with_base(map(&[("servers", "nats://host:4222")]))
            .with_binding("orders", map(&[("subject-allow", "orders.>")]))
            .with_binding("shipping", map(&[("subject-allow", "shipping.>")]))
            .with_workload_config(WorkloadConfigPolicy::Deny);

        let interfaces: HashSet<_> = [
            iface(Some("orders"), &[("ack-mode", "manual")]),
            iface(Some("shipping"), &[]),
        ]
        .into();
        let by_name = set
            .resolve_by_name(&interfaces, &nats_schema(), never_narrows())
            .unwrap();
        assert_eq!(by_name["orders"]["subject-allow"], "orders.>");
        assert_eq!(by_name["orders"]["ack-mode"], "manual");
        assert_eq!(by_name["shipping"]["subject-allow"], "shipping.>");
        assert_eq!(by_name["shipping"]["servers"], "nats://host:4222");
        assert!(!by_name["shipping"].contains_key("ack-mode"));
    }

    #[test]
    fn a_refusal_names_the_same_key_every_time() {
        let set = PluginBindingSet::new("wasmcloud-nats")
            .with_workload_config(WorkloadConfigPolicy::Deny);
        // Two host-owned keys, so they land in one finding and their order in
        // it is the thing under test.
        let workload = map(&[("creds", "/x.creds"), ("servers", "nats://x:4222")]);
        let first = set
            .resolve("", &workload, &nats_schema(), never_narrows())
            .unwrap_err()
            .to_string();
        for _ in 0..16 {
            assert_eq!(
                set.resolve("", &workload, &nats_schema(), never_narrows())
                    .unwrap_err()
                    .to_string(),
                first
            );
        }
        // Sorted, so `creds` leads.
        assert!(first.contains("`creds`, `servers`"), "got: {first}");
    }

    #[test]
    fn a_workload_may_narrow_a_ceiling_and_not_widen_it() {
        let set = PluginBindingSet::new("wasmcloud-nats")
            .with_binding("orders", map(&[("subject-allow", "orders.>")]))
            .with_workload_config(WorkloadConfigPolicy::Deny);

        let resolved = set
            .resolve(
                "orders",
                &map(&[("subject-allow", "orders.received")]),
                &nats_schema(),
                prefix_narrows(),
            )
            .expect("asking for less than the ceiling is the point of a ceiling");
        assert_eq!(
            resolved["subject-allow"], "orders.received",
            "the resolved value is the manifest's, never a computed intersection"
        );

        // A workload that sets nothing takes the whole ceiling: narrowing is
        // opt-in, so the default posture stays the maximum the operator gave.
        let untouched = set
            .resolve(
                "orders",
                &crate::wit::Config::new(),
                &nats_schema(),
                prefix_narrows(),
            )
            .unwrap();
        assert_eq!(untouched["subject-allow"], "orders.>");

        let err = set
            .resolve(
                "orders",
                &map(&[("subject-allow", "orders.received,billing.>")]),
                &nats_schema(),
                prefix_narrows(),
            )
            .unwrap_err()
            .to_string();
        assert!(err.contains("`billing.>` is outside it"), "got: {err}");
    }

    #[test]
    fn host_owned_keys_upgrades_a_ceiling_to_the_hosts_alone() {
        // Naming a key explicitly reads as "mine", and hands an operator a
        // per-key opt-out of narrowing without a change to the plugin.
        let set = PluginBindingSet::new("wasmcloud-nats")
            .with_binding("orders", map(&[("subject-allow", "orders.>")]))
            .with_host_owned_keys(["subject-allow"])
            .with_workload_config(WorkloadConfigPolicy::Deny);

        assert_eq!(
            set.ownership_of("subject-allow", &nats_schema()),
            KeyOwnership::Host
        );
        let err = set
            .resolve(
                "orders",
                &map(&[("subject-allow", "orders.received")]),
                &nats_schema(),
                prefix_narrows(),
            )
            .unwrap_err()
            .to_string();
        assert!(err.contains("belong to the operator"), "got: {err}");
    }

    #[test]
    fn warn_reports_everything_deny_would_refuse_and_changes_nothing() {
        let declaration = |policy| {
            PluginBindingSet::new("wasmcloud-nats")
                .with_base(map(&[("servers", "nats://host:4222")]))
                .with_binding("orders", map(&[("subject-allow", "orders.>")]))
                .with_workload_config(policy)
        };
        let workload = map(&[("servers", "nats://elsewhere:4222")]);

        declaration(WorkloadConfigPolicy::Deny)
            .resolve("orders", &workload, &nats_schema(), prefix_narrows())
            .expect_err("deny refuses");

        // `warn` must not change which value wins, or flipping it to `deny`
        // would not be a no-op when the log is quiet.
        let warned = declaration(WorkloadConfigPolicy::Warn)
            .resolve("orders", &workload, &nats_schema(), prefix_narrows())
            .expect("warn refuses nothing");
        let allowed = declaration(WorkloadConfigPolicy::Allow)
            .resolve("orders", &workload, &nats_schema(), prefix_narrows())
            .expect("allow refuses nothing");
        assert_eq!(warned, allowed);
        assert_eq!(warned["servers"], "nats://elsewhere:4222");
    }

    #[test]
    fn a_default_bundle_travels_together_and_is_skipped_as_a_whole() {
        let set = PluginBindingSet::new("wasmcloud-nats")
            .with_workload_config(WorkloadConfigPolicy::Allow)
            .with_default_bundle(
                "servers",
                [
                    ("servers", "nats://data:4222"),
                    ("tls-ca", "/certs/ca.crt"),
                    ("tls-cert", "/certs/tls.crt"),
                ],
            );

        let inherited = set
            .resolve(
                "",
                &crate::wit::Config::new(),
                &BindingSchema::empty(),
                never_narrows(),
            )
            .unwrap();
        assert_eq!(inherited["servers"], "nats://data:4222");
        assert_eq!(inherited["tls-ca"], "/certs/ca.crt");

        // Anchored: a binding pointed somewhere else takes none of it, because
        // certs are only valid for the address they were issued for.
        let elsewhere = set
            .resolve(
                "",
                &map(&[("servers", "nats://elsewhere:4222")]),
                &BindingSchema::empty(),
                never_narrows(),
            )
            .unwrap();
        assert_eq!(elsewhere["servers"], "nats://elsewhere:4222");
        assert!(!elsewhere.contains_key("tls-ca"), "{elsewhere:?}");
        assert!(!elsewhere.contains_key("tls-cert"), "{elsewhere:?}");
    }

    #[test]
    fn a_binding_named_after_its_own_plugin_is_refused() {
        let err = PluginBindingSet::new("wasmcloud-nats")
            .with_binding("wasmcloud-nats", map(&[("servers", "nats://x:4222")]))
            .validate_declaration()
            .unwrap_err()
            .to_string();
        assert!(err.contains("unreachable"), "got: {err}");

        PluginBindingSet::new("wasmcloud-nats")
            .with_binding("orders", Default::default())
            .validate_declaration()
            .unwrap();
    }

    #[test]
    fn a_plugin_this_build_lacks_warns_rather_than_refusing() {
        // A chart that renders an entry unconditionally must not turn a
        // feature-flag skew into a host that will not boot.
        PluginBindings::new()
            .with_plugin(PluginBindingSet::new("wasmcloud-nats"))
            .validate_against(&["wasi-keyvalue"])
            .expect("a known plugin this build lacks is inert, not fatal");

        let err = PluginBindings::new()
            .with_plugin(PluginBindingSet::new("wasmcloud-nat"))
            .validate_against(&["wasi-keyvalue"])
            .unwrap_err()
            .to_string();
        assert!(err.contains("`wasmcloud-nat`"), "got: {err}");
        assert!(err.contains("did you mean `wasmcloud-nats`"), "got: {err}");
    }

    #[test]
    fn entries_of_one_label_fold_before_the_host_layer_lands() {
        // The sequencing that matters: an operator-set key a workload overrides
        // on one entry and not another must not come back differing between
        // them and be refused as a conflict the workload never wrote.
        let set = PluginBindingSet::new("wasmcloud-nats")
            .with_base(map(&[("servers", "nats://host:4222")]))
            .with_workload_config(WorkloadConfigPolicy::Allow);

        let interfaces: HashSet<_> = [
            iface(None, &[("servers", "nats://guest:4222")]),
            iface(None, &[("core-subscriptions", "orders.new")]),
        ]
        .into();

        let resolved = set
            .resolve_by_name(&interfaces, &nats_schema(), never_narrows())
            .unwrap();
        assert_eq!(resolved[""]["servers"], "nats://guest:4222");
        assert_eq!(resolved[""]["core-subscriptions"], "orders.new");
    }

    #[test]
    fn entries_of_one_label_that_disagree_are_refused_by_key_name() {
        let set = PluginBindingSet::new("wasmcloud-nats");
        let interfaces: HashSet<_> = [
            iface(None, &[("servers", "nats://a:4222")]),
            iface(None, &[("SERVERS", "nats://b:4222")]),
        ]
        .into();
        let err = set
            .resolve_by_name(&interfaces, &nats_schema(), never_narrows())
            .unwrap_err()
            .to_string();
        assert!(err.contains("conflicting values for `"), "{err}");
        assert!(err.contains("servers"), "{err}");
        assert!(!err.contains("nats://"), "message leaks values: {err}");
    }

    /// Two spellings are one key only where the plugin says so. A plugin whose
    /// schema classifies nothing hands `interface.config` on as user data —
    /// `wasi:config` gives it straight to the guest — so `LOG_LEVEL` and
    /// `log-level` are two settings there, not a conflict, and neither may be
    /// rewritten on the way through.
    #[test]
    fn an_open_schema_folds_by_the_spelling_the_manifest_used() {
        let set = PluginBindingSet::new("wasi-config");
        let interfaces: HashSet<_> = [
            iface(None, &[("LOG_LEVEL", "debug")]),
            iface(None, &[("log-level", "info")]),
        ]
        .into();

        let resolved = set
            .resolve_by_name(&interfaces, &BindingSchema::empty(), never_narrows())
            .expect("unclassified keys are the guest's, and two spellings are two keys");
        assert_eq!(resolved[""]["LOG_LEVEL"], "debug");
        assert_eq!(resolved[""]["log-level"], "info");
    }

    /// The same rule on the delivered map: a key a plugin reads as user data
    /// has to arrive spelled the way it was written, or a guest asking for
    /// `LOG_LEVEL` gets nothing while the value sits under `log-level`.
    #[test]
    fn resolution_never_rewrites_a_key_the_manifest_wrote() {
        let interfaces: HashSet<_> = [iface(None, &[("LOG_LEVEL", "debug")])].into();

        // Passthrough: nothing declared, no schema.
        let bare = PluginBindingSet::new("wasi-config")
            .resolve_by_name(&interfaces, &BindingSchema::empty(), never_narrows())
            .unwrap();
        assert_eq!(bare[""]["LOG_LEVEL"], "debug");

        // And with an operator layer underneath, which is the path that does
        // the merging.
        let declared = PluginBindingSet::new("wasi-config")
            .with_base(map(&[("REGION", "us-east-1")]))
            .resolve_by_name(&interfaces, &BindingSchema::empty(), never_narrows())
            .unwrap();
        assert_eq!(declared[""]["LOG_LEVEL"], "debug");
        assert_eq!(declared[""]["REGION"], "us-east-1");
    }

    #[test]
    fn with_default_does_not_override_the_operator() {
        let set = PluginBindingSet::new("p")
            .with_base(map(&[("servers", "nats://operator:4222")]))
            .with_default("servers", "nats://flag:4222")
            .with_default("name", "wash");
        assert_eq!(set.host_layer("")["servers"], "nats://operator:4222");
        assert_eq!(set.host_layer("")["name"], "wash");
    }

    #[test]
    fn host_layers_yields_each_named_binding_over_the_base() {
        let set = PluginBindingSet::new("kv")
            .with_base(map(&[("url", "redis://host:6379")]))
            .with_binding("cache", map(&[("bucket", "cache")]))
            .with_binding("sessions", map(&[("url", "redis://other:6379")]));

        let schema = BindingSchema::empty();
        let layers: BTreeMap<&str, Config> = set
            .host_layers(&schema)
            .map(|(name, layer, _)| (name, layer))
            .collect();
        assert_eq!(layers["cache"]["url"], "redis://host:6379");
        assert_eq!(layers["cache"]["bucket"], "cache");
        assert_eq!(layers["sessions"]["url"], "redis://other:6379");
        // The base alone is not a layer: it need not be complete on its own.
        assert_eq!(layers.len(), 2);
        assert_eq!(set.base()["url"], "redis://host:6379");
    }

    /// A named binding that sets no anchor is complete by the time the plugin
    /// sees it, so it has to be complete when the plugin *validates* it too.
    /// Without the bundle here, the ordinary "second binding on the same
    /// cluster, declared only for a narrower grant" fails the host at startup.
    #[test]
    fn host_layers_carry_the_default_bundle() {
        let set = PluginBindingSet::new("nats")
            .with_binding("orders", map(&[("subject-allow", "orders.>")]))
            .with_binding("archive", map(&[("servers", "nats://archive:4222")]))
            .with_default_bundle(
                "servers",
                [("servers", "nats://data-plane:4222"), ("tls-ca", "/ca.crt")],
            );

        let schema = BindingSchema::empty();
        let layers: BTreeMap<&str, Config> = set
            .host_layers(&schema)
            .map(|(name, layer, _)| (name, layer))
            .collect();
        assert_eq!(layers["orders"]["servers"], "nats://data-plane:4222");
        assert_eq!(layers["orders"]["tls-ca"], "/ca.crt");

        // Anchored: naming an address takes neither it nor the certs issued
        // for it.
        assert_eq!(layers["archive"]["servers"], "nats://archive:4222");
        assert!(!layers["archive"].contains_key("tls-ca"));

        // `host_layer` still reports what the operator wrote, and nothing more.
        assert!(!set.host_layer("orders").contains_key("servers"));
    }

    /// A secret supplying the anchor counts as setting it, so the startup check
    /// sees neither the host's address nor the credentials issued for it.
    #[test]
    fn a_pending_anchor_keeps_the_default_bundle_out() {
        let set = PluginBindingSet::new("nats")
            .with_binding("orders", Default::default())
            .with_binding_secrets(
                "orders",
                HashMap::from([(
                    "servers".to_string(),
                    PluginSecretRef {
                        source: "orders-nats".into(),
                        plugin: "vault".into(),
                        key: "nats/servers".into(),
                        grant: crate::plugin::WorkloadGrant::All,
                    },
                )]),
            )
            .with_default_bundle(
                "servers",
                [("servers", "nats://data-plane:4222"), ("tls-ca", "/ca.crt")],
            );
        let schema = BindingSchema::empty();
        let (_, layer, pending) = set.host_layers(&schema).next().unwrap();
        assert!(layer.is_empty(), "{layer:?}");
        assert_eq!(pending, BTreeSet::from(["servers".to_string()]));
    }

    /// Sorted and unique, so an id added by hand goes where it belongs and a
    /// duplicate is caught rather than merged silently by the reader's eye.
    #[test]
    fn the_known_plugin_roster_is_sorted_and_unique() {
        let roster = crate::plugin::KNOWN_PLUGIN_IDS;
        let mut sorted = roster.to_vec();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted, roster, "KNOWN_PLUGIN_IDS must be sorted and unique");
    }

    #[test]
    fn validate_against_names_the_unknown_id() {
        let bindings = PluginBindings::new().with_plugin(PluginBindingSet::new("wasmcloud-nat"));
        let err = bindings
            .validate_against(&["wasmcloud-nats", "wasi-keyvalue"])
            .unwrap_err()
            .to_string();
        assert!(err.contains("`wasmcloud-nat`"), "got: {err}");
        assert!(err.contains("wasmcloud-nats"), "got: {err}");

        PluginBindings::new()
            .with_plugin(PluginBindingSet::new("wasmcloud-nats"))
            .validate_against(&["wasmcloud-nats"])
            .unwrap();
    }

    #[test]
    fn workload_config_policy_round_trips_through_its_spelling() {
        for policy in [WorkloadConfigPolicy::Allow, WorkloadConfigPolicy::Deny] {
            assert_eq!(
                policy.as_str().parse::<WorkloadConfigPolicy>().unwrap(),
                policy
            );
        }
        assert!("sometimes".parse::<WorkloadConfigPolicy>().is_err());
    }

    /// A schema standing in for a plugin whose reader takes one property under
    /// two names and classifies neither, which is `cosmonic:kafka`'s shape.
    fn aliased_schema() -> BindingSchema {
        BindingSchema::with_host_owned_keys(["plugin-library-paths"])
            .and_aliases([("bootstrap.servers", "metadata.broker.list")])
    }

    /// The case `and_aliases` exists for: an operator names one spelling and
    /// the other is claimed with it.
    ///
    /// `hostOwnedKeys` is the operator's list, so a plugin cannot make it
    /// alias-correct by enumerating spellings the way it can its own schema.
    #[test]
    fn a_declared_host_owned_key_is_claimed_under_every_spelling() {
        let set = PluginBindingSet::new("kafka").with_host_owned_keys(["bootstrap.servers"]);
        let schema = aliased_schema();

        for spelling in [
            "bootstrap.servers",
            "metadata.broker.list",
            "METADATA.BROKER.LIST",
        ] {
            assert_eq!(
                set.ownership_of(spelling, &schema),
                KeyOwnership::Host,
                "`{spelling}` is the same key the operator claimed"
            );
        }
    }

    /// Naming the other spelling claims the same pair, so an operator does not
    /// have to know which one the plugin calls the representative.
    #[test]
    fn either_spelling_of_a_pair_claims_both() {
        let set = PluginBindingSet::new("kafka").with_host_owned_keys(["metadata.broker.list"]);
        let schema = aliased_schema();

        assert_eq!(
            set.ownership_of("bootstrap.servers", &schema),
            KeyOwnership::Host
        );
    }

    /// Under `deny` the refusal names the spelling the workload wrote, not the
    /// one the operator did: that is the line the manifest has to edit.
    #[test]
    fn deny_refuses_an_alias_of_a_declared_host_owned_key() {
        let set = PluginBindingSet::new("kafka")
            .with_base(map(&[("bootstrap.servers", "operator:9092")]))
            .with_host_owned_keys(["bootstrap.servers"])
            .with_workload_config(WorkloadConfigPolicy::Deny);

        let err = set
            .resolve(
                UNNAMED_BINDING,
                &map(&[("metadata.broker.list", "workload:9092")]),
                &aliased_schema(),
                never_narrows(),
            )
            .expect_err("an alias of a claimed key is that key");
        let err = format!("{err:#}");
        assert!(err.contains("metadata.broker.list"), "{err}");
    }

    /// Precedence is "last wins" between the host layer and the workload's,
    /// and that holds across spellings or it does not hold at all.
    ///
    /// Both surviving is worse than the wrong one winning: the plugin hands
    /// its whole config to a reader that resolves the pair itself, out of a
    /// map with no order.
    #[test]
    fn a_workload_alias_replaces_the_operators_spelling_rather_than_joining_it() {
        let set = PluginBindingSet::new("kafka")
            .with_base(map(&[("bootstrap.servers", "operator:9092")]))
            .with_workload_config(WorkloadConfigPolicy::Allow);

        let resolved = set
            .resolve(
                UNNAMED_BINDING,
                &map(&[("metadata.broker.list", "workload:9092")]),
                &aliased_schema(),
                never_narrows(),
            )
            .expect("an unclaimed key is the workload's to write");

        assert_eq!(resolved.len(), 1, "one broker, not two: {resolved:?}");
        assert_eq!(resolved["metadata.broker.list"], "workload:9092");
    }

    /// The same, the other way round. Neither spelling is the privileged one:
    /// which of a pair a plugin happens to list first is an implementation
    /// detail of the plugin, not a rule about who may overwrite whom.
    #[test]
    fn precedence_across_a_pair_does_not_depend_on_which_side_is_written() {
        let set = PluginBindingSet::new("kafka")
            .with_base(map(&[("metadata.broker.list", "operator:9092")]))
            .with_workload_config(WorkloadConfigPolicy::Allow);

        let resolved = set
            .resolve(
                UNNAMED_BINDING,
                &map(&[("bootstrap.servers", "workload:9092")]),
                &aliased_schema(),
                never_narrows(),
            )
            .expect("an unclaimed key is the workload's to write");

        assert_eq!(resolved.len(), 1, "one broker, not two: {resolved:?}");
        assert_eq!(resolved["bootstrap.servers"], "workload:9092");
    }

    /// A ceiling is found under either spelling, so a workload narrowing a
    /// grant written one way is checked against it rather than refused for a
    /// ceiling "this host declares none of".
    #[test]
    fn a_ceiling_is_found_under_either_spelling_of_its_key() {
        let schema = BindingSchema::with_host_owned_keys(["servers"])
            .and_host_ceiling_keys(["subject-allow"])
            .and_aliases([("subject-allow", "subjects")]);
        let set = PluginBindingSet::new("p")
            .with_binding("orders", map(&[("subject-allow", "orders.>")]))
            .with_workload_config(WorkloadConfigPolicy::Deny);

        let resolved = set
            .resolve(
                "orders",
                &map(&[("subjects", "orders.received")]),
                &schema,
                prefix_narrows(),
            )
            .expect("the other spelling names the same grant, and this narrows it");
        assert_eq!(resolved.len(), 1, "one grant, not two: {resolved:?}");
        assert_eq!(resolved["subjects"], "orders.received");

        let err = set
            .resolve(
                "orders",
                &map(&[("subjects", "billing.>")]),
                &schema,
                prefix_narrows(),
            )
            .expect_err("widening is still widening under the other spelling");
        assert!(format!("{err:#}").contains("billing.>"));
    }

    /// A binding that resolves without a required key is refused, whoever was
    /// supposed to supply it.
    #[test]
    fn a_binding_missing_a_required_key_is_refused() {
        let schema = BindingSchema::empty().and_required_keys(["bootstrap.servers"]);
        let set = PluginBindingSet::new("kafka").with_workload_config(WorkloadConfigPolicy::Allow);

        let err = set
            .resolve(UNNAMED_BINDING, &map(&[]), &schema, never_narrows())
            .expect_err("a binding with no address is incomplete");
        let err = format!("{err:#}");
        assert!(err.contains("bootstrap.servers"), "{err}");
    }

    /// `allow` is about who may write a key, not about whether the binding is
    /// complete, so it cannot wave this through.
    #[test]
    fn a_required_key_is_enforced_under_every_policy() {
        let schema = BindingSchema::empty().and_required_keys(["bootstrap.servers"]);
        for policy in [
            WorkloadConfigPolicy::Allow,
            WorkloadConfigPolicy::Warn,
            WorkloadConfigPolicy::Deny,
        ] {
            let set = PluginBindingSet::new("kafka").with_workload_config(policy);
            assert!(
                set.resolve(UNNAMED_BINDING, &map(&[]), &schema, never_narrows())
                    .is_err(),
                "`{}` must not permit an incomplete binding",
                policy.as_str()
            );
        }
    }

    /// Any layer satisfies it: the operator's, or the workload's own entry.
    #[test]
    fn a_required_key_is_satisfied_from_any_layer() {
        let schema = BindingSchema::empty().and_required_keys(["bootstrap.servers"]);

        let from_operator = PluginBindingSet::new("kafka")
            .with_base(map(&[("bootstrap.servers", "operator:9092")]))
            .resolve(UNNAMED_BINDING, &map(&[]), &schema, never_narrows());
        assert!(from_operator.is_ok(), "{from_operator:?}");

        let from_workload = PluginBindingSet::new("kafka")
            .with_workload_config(WorkloadConfigPolicy::Allow)
            .resolve(
                UNNAMED_BINDING,
                &map(&[("bootstrap.servers", "workload:9092")]),
                &schema,
                never_narrows(),
            );
        assert!(from_workload.is_ok(), "{from_workload:?}");
    }

    /// The other spelling of a required key satisfies it, or the requirement
    /// is a demand for one particular name rather than for a value.
    #[test]
    fn a_required_key_is_satisfied_by_its_alias() {
        let schema = BindingSchema::empty()
            .and_aliases([("bootstrap.servers", "metadata.broker.list")])
            .and_required_keys(["bootstrap.servers"]);

        let resolved = PluginBindingSet::new("kafka")
            .with_base(map(&[("metadata.broker.list", "operator:9092")]))
            .resolve(UNNAMED_BINDING, &map(&[]), &schema, never_narrows());
        assert!(resolved.is_ok(), "{resolved:?}");
    }

    /// Passthrough skips resolution outright, so a schema that says anything
    /// at all has to read as non-empty or its declarations are skipped with it.
    #[test]
    fn a_schema_declaring_only_aliases_or_required_keys_is_not_empty() {
        assert!(BindingSchema::empty().is_empty());
        assert!(!BindingSchema::empty().and_aliases([("a", "b")]).is_empty());
        assert!(!BindingSchema::empty().and_required_keys(["a"]).is_empty());
    }

    /// Pairs that share a spelling are one group, not two. A plugin listing
    /// `(a, b)` and `(b, c)` has named three spellings of one key, and two of
    /// them resolving to a different identity than the third would be the
    /// original bug wearing a hat.
    #[test]
    fn pairs_sharing_a_spelling_join_one_group() {
        let schema = BindingSchema::empty().and_aliases([("a", "b"), ("b", "c")]);

        let identity = schema.canonical("a");
        for spelling in ["a", "b", "c"] {
            assert_eq!(
                schema.canonical(spelling),
                identity,
                "`{spelling}` is the same key as `a`"
            );
            assert!(schema.identifies(spelling), "`{spelling}` is a named key");
        }
    }

    /// Declaring the group in the other order reaches the same schema.
    #[test]
    fn alias_declaration_order_does_not_change_the_schema() {
        let forwards = BindingSchema::empty().and_aliases([("a", "b"), ("b", "c")]);
        let backwards = BindingSchema::empty().and_aliases([("c", "b"), ("b", "a")]);

        let one = |s: &BindingSchema| {
            let first = s.canonical("a");
            ["a", "b", "c"].iter().all(|k| s.canonical(k) == first)
        };
        assert!(one(&forwards) && one(&backwards));
    }

    /// Two entries of one binding writing one key two ways still have to agree.
    #[test]
    fn one_binding_cannot_split_a_key_across_its_two_spellings() {
        let set = PluginBindingSet::new("kafka");
        let interfaces = HashSet::from([
            iface(None, &[("bootstrap.servers", "a:9092")]),
            iface(None, &[("metadata.broker.list", "b:9092")]),
        ]);

        let err = set
            .resolve_by_name(&interfaces, &aliased_schema(), never_narrows())
            .expect_err("one key with two values is a conflict however it is spelled");
        let err = format!("{err:#}");
        assert!(err.contains("bootstrap.servers"), "{err}");
    }

    /// A plugin that declares no aliases is unchanged: two keys a guest chose
    /// are two settings, and folding them would refuse a manifest that is fine.
    #[test]
    fn an_unaliased_schema_still_compares_unknown_keys_verbatim() {
        let set = PluginBindingSet::new("opaque")
            .with_base(map(&[("some_key", "host")]))
            .with_workload_config(WorkloadConfigPolicy::Allow);

        let resolved = set
            .resolve(
                UNNAMED_BINDING,
                &map(&[("some-key", "workload")]),
                &BindingSchema::empty(),
                never_narrows(),
            )
            .expect("an open schema classifies nothing");

        assert_eq!(resolved.len(), 2, "two distinct keys: {resolved:?}");
    }

    /// Declaring an alias must not quietly give the host a claim on the key.
    /// Identity and ownership are separate questions.
    #[test]
    fn an_alias_alone_grants_no_ownership() {
        assert_eq!(
            aliased_schema().ownership("bootstrap.servers"),
            KeyOwnership::Workload
        );
    }

    /// An explicit alias declaration remains meaningful when the ordinary key
    /// fold already makes its two spellings equal. Alias-only schemas rely on
    /// the declaration itself to opt these keys into merging.
    #[test]
    fn canonically_equal_aliases_still_mark_the_key_as_identified() {
        let schema = BindingSchema::empty().and_aliases([("client_id", "client-id")]);
        assert!(!schema.is_empty());
        assert!(schema.identifies("client_id"));
        assert!(schema.identifies("CLIENT-ID"));

        let resolved = PluginBindingSet::new("p")
            .with_base(map(&[("client_id", "operator")]))
            .with_workload_config(WorkloadConfigPolicy::Allow)
            .resolve(
                UNNAMED_BINDING,
                &map(&[("client-id", "workload")]),
                &schema,
                never_narrows(),
            )
            .expect("the explicit pair is one key");
        assert_eq!(resolved.len(), 1, "one key, not two: {resolved:?}");
        assert_eq!(resolved["client-id"], "workload");
    }

    /// The same, reached the other way: a key classified *after* the alias
    /// that joined it to another lands on the shared slot through `classify`,
    /// which must not overwrite the stricter answer already there.
    #[test]
    fn classifying_after_an_alias_keeps_the_stricter_ownership() {
        let closed_last = BindingSchema::with_host_owned_keys(["host-name"])
            .and_aliases([("host-name", "other-name")])
            .and_workload_owned_keys(["other-name"]);
        let ceiling_last = BindingSchema::with_host_owned_keys(["host-name"])
            .and_aliases([("host-name", "other-name")])
            .and_host_ceiling_keys(["other-name"]);

        for schema in [closed_last, ceiling_last] {
            assert_eq!(schema.ownership("host-name"), KeyOwnership::Host);
            assert_eq!(schema.ownership("other-name"), KeyOwnership::Host);
        }
    }

    /// A representative chooses a spelling, not the weaker ownership of two
    /// declarations which turn out to describe one key.
    #[test]
    fn joining_aliases_keeps_the_stricter_ownership() {
        let workload_first = BindingSchema::with_host_owned_keys(["host-name"])
            .and_workload_owned_keys(["workload-name"])
            .and_aliases([("workload-name", "host-name")]);
        let host_first = BindingSchema::with_host_owned_keys(["host-name"])
            .and_workload_owned_keys(["workload-name"])
            .and_aliases([("host-name", "workload-name")]);

        for schema in [workload_first, host_first] {
            assert_eq!(schema.ownership("host-name"), KeyOwnership::Host);
            assert_eq!(schema.ownership("workload-name"), KeyOwnership::Host);
        }
    }

    /// Two values for one aliased key in an operator layer are ambiguous in
    /// exactly the same way as two workload entries that disagree.
    #[test]
    fn conflicting_aliases_in_one_operator_layer_are_refused() {
        let set = PluginBindingSet::new("kafka").with_base(map(&[
            ("bootstrap.servers", "one:9092"),
            ("metadata.broker.list", "two:9092"),
        ]));
        let schema = aliased_schema();

        let startup = set
            .reject_unknown_keys(&schema)
            .expect_err("startup validation must reject the conflict")
            .to_string();
        assert!(startup.contains("bootstrap.servers"), "{startup}");
        assert!(startup.contains("metadata.broker.list"), "{startup}");
        assert!(
            !startup.contains("one:9092"),
            "must not expose values: {startup}"
        );

        let resolution = set
            .resolve(
                UNNAMED_BINDING,
                &crate::wit::Config::new(),
                &schema,
                never_narrows(),
            )
            .expect_err("direct resolution must reject the same conflict");
        assert!(format!("{resolution:#}").contains("conflicting values"));
    }

    /// Agreeing aliases in one operator layer are harmless, but only one may
    /// reach a reader that resolves the pair itself.
    #[test]
    fn agreeing_aliases_in_one_operator_layer_collapse_to_one_entry() {
        let set = PluginBindingSet::new("kafka").with_base(map(&[
            ("bootstrap.servers", "same:9092"),
            ("metadata.broker.list", "same:9092"),
        ]));
        let schema = aliased_schema();

        set.reject_unknown_keys(&schema).unwrap();
        let resolved = set
            .resolve(
                UNNAMED_BINDING,
                &crate::wit::Config::new(),
                &schema,
                never_narrows(),
            )
            .unwrap();
        assert_eq!(resolved.len(), 1, "one broker key: {resolved:?}");
    }

    #[test]
    fn an_explicit_empty_egress_policy_is_deny_all() {
        assert!(
            PluginBindingSet::new("native")
                .egress_policy(&crate::sockets::policy::SocketPolicy::default())
                .is_none()
        );
        let declared = PluginBindingSet::new("native").with_egress_policy(
            Arc::from([]),
            Arc::from([]),
            Arc::from([]),
        );
        let policy = declared
            .egress_policy(&crate::sockets::policy::SocketPolicy {
                host_loopback_enabled: true,
                ..Default::default()
            })
            .expect("an explicit empty policy remains declared");
        assert!(
            policy
                .check_url(
                    "tcp://example.com:9000",
                    crate::host::declared_port::Protocol::Tcp,
                    9000,
                )
                .is_err()
        );
    }
}
