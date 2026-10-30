# RAM Guardian

Service systemd utilisateur qui empêche les builds lourds de geler le poste. Il surveille la
pression mémoire par triggers PSI et notifie le bureau. À terme, il freinera, gèlera ou tuera
(opt-in) les seuls builds qu'il a lancés lui-même.

Ce qui le distingue de systemd-oomd, earlyoom ou nohang : il agit avant le manque de mémoire, sur
le build seulement, de façon réversible, et il explique chacune de ses décisions.

**État : jalon M1** (observer et alerter), plus la pause opt-in de conteneurs Docker (v0.3).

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
| `ram-guardian why [-n N]` | dernières transitions, valeurs PSI / vmstat qui les ont causées, action faite |
| `ram-guardian resume` | relance tout de suite les conteneurs que le daemon a mis en pause |

La config est dans `~/.config/ram-guardian/config.toml` : le mode et les seuils, en % du temps
passé en stall, mesuré seconde par seconde. Un trigger PSI seul ne fait pas monter d'état :
il faut `confirm_samples` mesures consécutives au-dessus du seuil (2 par défaut), pour qu'un
pic isolé ne déclenche rien.

## Pause de conteneurs Docker (opt-in)

```toml
mode = "auto"

[docker]
pause_on_critical = ["api-gateway"]
```

En mode `auto`, le daemon met ces conteneurs en pause (`docker pause`, via
`/var/run/docker.sock`) en entrant en `CRITICAL`, et les relance dès qu'il en sort. Il le fait
aussi au passage en `observe` et sur `ram-guardian resume`. Il ne relance jamais un conteneur
qu'il n'a pas lui-même mis en pause. La liste est tenue dans `$XDG_RUNTIME_DIR/ram-guardian.paused` :
après un crash, le daemon relance au démarrage ce qu'il avait laissé en pause.

La pause arrête la croissance du conteneur, mais ne libère pas sa mémoire. Pendant la pause,
le service ne répond plus. Il faut être dans le groupe `docker`. Après une modification de la
config, redémarre le service : `systemctl --user restart ram-guardian`.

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
