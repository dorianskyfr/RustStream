# Installateur Windows

`ruststream.iss` est le script [Inno Setup](https://jrsoftware.org/isinfo.php)
de RustStream : installation **par utilisateur** (aucun droit administrateur),
qui dépose `ruststream.exe` (bureau), `ruststream-cli.exe` et
`ruststream-relay.exe` dans `%LOCALAPPDATA%\Programs\RustStream`, avec
raccourcis dans le menu Démarrer et un désinstalleur standard.

Construction locale, depuis la racine du dépôt :

```powershell
cargo build --release
& "C:\Program Files (x86)\Inno Setup 6\ISCC.exe" installer\ruststream.iss
# → target\installer\RustStream-Setup-<version>-x64.exe
```

La version vient du define `AppVersion` (défaut dans le script ; le
workflow `.github/workflows/release.yml` le surcharge depuis le tag git).

Les données utilisateur (`%APPDATA%\RustStream` : identité de l'appareil,
paramètres, appareils de confiance, exports de session) ne sont **pas**
supprimées par le désinstalleur : l'identité est ce que les autres
ordinateurs reconnaissent, la perdre obligerait à refaire tous les
appairages.
