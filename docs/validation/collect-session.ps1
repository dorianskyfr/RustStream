# collect-session.ps1 — Prépare la collecte d'une session de validation RustStream.
#
# Ce que fait ce script :
#   1. Crée un dossier horodaté  session-AAAA-MM-JJ-HHMM\  dans le dossier courant.
#   2. Y écrit infos.txt : date, nom de la machine, GPU, version de Windows,
#      adresses IP locales.
#   3. Affiche les commandes de lancement (hôte / client / benchmarks) qui
#      redirigent les journaux vers logs.txt de ce dossier.
#
# Pourquoi la redirection : les journaux de RustStream sont émis par la crate
# `tracing` sur la sortie d'erreur (stderr), dans le CLI comme dans
# l'application de bureau. Sans redirection, ils disparaissent avec la
# fenêtre console. Le niveau se règle par la variable RUST_LOG
# (EnvFilter) : -LogLevel info par défaut, debug pour un diagnostic précis
# (volumineux, à éviter pendant les mesures de performance).
#
# Ce script n'installe rien, ne modifie ni le pare-feu ni le registre et ne
# demande pas les droits administrateur.
#
# Exemple :
#   powershell -ExecutionPolicy Bypass -File .\collect-session.ps1
#   powershell -ExecutionPolicy Bypass -File .\collect-session.ps1 -LogLevel debug
#
# Après le lancement, suivre les commandes affichées à l'écran, puis lancer
# la session depuis la fenêtre de l'application comme décrit dans
# PROCEDURE-DEUX-PC.md. À la fin, conserver tout le dossier session-* :
# c'est la preuve de la session (voir GRILLE-RESULTATS.md).

param(
    # Niveau de journalisation tracing (trace, debug, info, warn, error).
    [string]$LogLevel = "info",

    # Dossier où créer le dossier de session (par défaut : dossier courant).
    [string]$BaseDir = "."
)

$ErrorActionPreference = "Stop"

# --- 1. Dossier horodaté -----------------------------------------------------

$stamp = Get-Date -Format "yyyy-MM-dd-HHmm"
$sessionDir = Join-Path $BaseDir "session-$stamp"
New-Item -ItemType Directory -Path $sessionDir -Force | Out-Null
$sessionDir = (Resolve-Path $sessionDir).Path

# --- 2. infos.txt ------------------------------------------------------------

$os = Get-CimInstance Win32_OperatingSystem
$gpus = Get-CimInstance Win32_VideoController | ForEach-Object { $_.Name }
$ips = Get-NetIPAddress -AddressFamily IPv4 -ErrorAction SilentlyContinue |
    Where-Object { $_.IPAddress -notlike "169.254.*" -and $_.IPAddress -ne "127.0.0.1" } |
    ForEach-Object { "$($_.InterfaceAlias) : $($_.IPAddress)" }

$infos = @(
    "Session RustStream - informations machine"
    "Date            : $(Get-Date -Format 'yyyy-MM-dd HH:mm:ss')"
    "Machine         : $env:COMPUTERNAME"
    "Utilisateur     : $env:USERNAME"
    "Windows         : $($os.Caption) (build $($os.BuildNumber))"
    "GPU             : $($gpus -join '; ')"
    "IP locales      :"
    ($ips | ForEach-Object { "  - $_" })
    "RUST_LOG        : $LogLevel"
    "Dossier session : $sessionDir"
)
$infos | Out-File -FilePath (Join-Path $sessionDir "infos.txt") -Encoding utf8

# --- 3. Environnement de la session ------------------------------------------

# Valable pour les processus lancés depuis CETTE fenêtre PowerShell.
$env:RUST_LOG = $LogLevel

$logs = Join-Path $sessionDir "logs.txt"

Write-Host ""
Write-Host "Dossier de session : $sessionDir"
Write-Host "infos.txt ecrit. RUST_LOG=$LogLevel pour cette fenetre."
Write-Host ""
Write-Host "Lancer UNE des commandes suivantes depuis cette fenetre"
Write-Host "(les journaux iront dans logs.txt du dossier de session) :"
Write-Host ""
Write-Host "  Hote (CLI)      : .\ruststream-cli.exe host 2>> `"$logs`""
Write-Host "  Client (CLI)    : .\ruststream-cli.exe connect <IP-HOTE> 2>> `"$logs`""
Write-Host "  Application     : .\ruststream.exe 2>> `"$logs`""
Write-Host ""
Write-Host "Benchmarks (validation materielle, PROCEDURE-DEUX-PC.md section 3) :"
Write-Host "  .\ruststream-cli.exe bench-loopback --size 1920x1080 --fps 60 --seconds 10 --encoder hardware --decoder hardware 2>> `"$logs`""
Write-Host "  .\ruststream-cli.exe bench-capture --seconds 5 2>> `"$logs`""
Write-Host ""
Write-Host "Note : '>>' ajoute au fichier sans l'ecraser, toutes les commandes"
Write-Host "d'une meme session alimentent donc le meme logs.txt."
