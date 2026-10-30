# RAM Guardian

Service systemd utilisateur qui empêche les builds lourds de geler le poste. Il surveille la
pression mémoire par triggers PSI et notifie le bureau. À terme, il freinera, gèlera ou tuera
(opt-in) les seuls builds qu'il a lancés lui-même.

Ce qui le distingue de systemd-oomd, earlyoom ou nohang : il agit avant le manque de mémoire, sur
le build seulement, de façon réversible, et il explique chacune de ses décisions.

**État : jalon M1** (observer et alerter). Le daemon n'agit encore sur aucun processus.

## Prérequis

- Linux ≥ 6.4 (triggers PSI sans root), cgroup v2, systemd utilisateur
- Rust stable (aucune bibliothèque système à installer)

## Installation

```sh
cargo install --path .
ram-guardian setup            # écrit et démarre ~/.config/systemd/user/ram-guardian.service
ram-guardian status
```

`ram-guardian setup --uninstall` retire le service et garde la config.

## Commandes

| Commande | Rôle |
| --- | --- |
| `ram-guardian status` | état, mode, pression courante |
| `ram-guardian mode [observe\|auto]` | lit ou change le mode (persisté) |
| `ram-guardian why [-n N]` | dernières transitions et valeurs PSI / vmstat qui les ont causées |

La config est dans `~/.config/ram-guardian/config.toml` : le mode et les seuils, en % du temps
passé en stall, mesuré seconde par seconde. Un trigger PSI seul ne fait pas monter d'état :
il faut `confirm_samples` mesures consécutives au-dessus du seuil (2 par défaut), pour qu'un
pic isolé ne déclenche rien.

## Tester sans risque

```sh
cargo build --release --example pressure-gen
systemd-run --user --scope -p MemoryMax=1G -p MemorySwapMax=256M \
    target/release/examples/pressure-gen 1100M 30
ram-guardian why
```

La pression est réelle, mais confinée au scope.

## Développement

```sh
cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test
```
