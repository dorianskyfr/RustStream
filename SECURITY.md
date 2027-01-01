# Sécurité de RustStream

## Modèle de menace

| Menace | Protection |
|---|---|
| Écoute du réseau | QUIC + TLS 1.3 sur tout le trafic (vidéo, entrées, contrôle) |
| Connexion d'un appareil inconnu | Authentification mutuelle par certificat ; liste de confiance côté hôte ; appairage avec approbation explicite |
| Homme du milieu à l'appairage | Code de 6 chiffres (SAS) dérivé des deux empreintes **et de nombres aléatoires frais échangés par engagement/révélation**, affiché sur les deux écrans ; **les deux utilisateurs doivent confirmer**. Un attaquant ne peut pas choisir le code : 1 chance sur 1 000 000 par tentative, tentatives limitées |
| Usurpation d'un hôte connu | Empreinte de l'hôte épinglée côté client : la poignée TLS échoue si le certificat change |
| Faux hôte annoncé sur le LAN | Les balises de découverte ne sont pas authentifiées et ne servent que d'indice ; un hôte inconnu impose toujours l'appairage avec confirmation locale du code |
| Relais de rendez-vous malveillant ou compromis | Le relais ne voit que les adresses IP, les codes de session et des paquets QUIC chiffrés de bout en bout : il ne peut ni lire ni modifier le contenu (TLS 1.3 + épinglage d'empreinte / appairage SAS inchangés). Il peut au pire refuser le service ou mettre les deux pairs en relation — l'appairage reste le garde-fou. Voir « Relais de rendez-vous » ci-dessous |
| Force brute sur l'appairage | 5 échecs max par adresse IP et par minute ; délai d'approbation 60 s |
| Messages malformés | Taille bornée avant allocation, rejet des octets résiduels, validation sémantique de chaque message, en-têtes vidéo vérifiés |
| Vol de la clé privée | Clé chiffrée par DPAPI (liée au compte Windows), entropie propre à l'application |
| Contrôle à l'insu de l'utilisateur | Partage désactivé par défaut ; bandeau « Session active » permanent et bouton « Terminer » sur l'hôte |
| Touches bloquées après une coupure | L'injecteur relâche toutes les touches et boutons enfoncés à la fin de la session |

## Identité et appairage

- Chaque installation génère une paire de clés ECDSA P-256 et un certificat auto-signé. L'identité est l'empreinte SHA-256 du certificat ; aucune autorité de certification.
- TLS vérifie la signature de la poignée de main (preuve de possession de la clé). La chaîne de certificats est remplacée par la vérification d'empreinte : épinglage côté client, liste de confiance côté hôte.
- Appairage : le client indique `request_pairing`. L'hôte envoie un engagement `H(empreinte_hôte ‖ Nh)` sur un nombre aléatoire `Nh` ; le client répond avec son nombre `Nc` ; l'hôte révèle `Nh`, que le client vérifie. Le code vaut `H(empreinte_client ‖ empreinte_hôte ‖ Nc ‖ Nh) mod 10⁶`. Un code dérivé seulement des empreintes publiques (version initiale) pouvait être forcé hors ligne par un attaquant générant des certificats : corrigé suite à la revue Codex du 2026-11-17. L'hôte affiche le nom de l'appareil et le code, son utilisateur approuve ; l'utilisateur du client confirme que le code est identique. Aucune image n'est affichée ni aucune entrée envoyée avant les deux confirmations.
- Révocation : Paramètres › Appareils autorisés › Révoquer (ou `ruststream-cli trusted --revoke`). La connexion suivante de cet appareil exige un nouvel appairage.

## Exposition réseau

- Rien n'écoute tant que « Partager » est désactivé (défaut).
- Aucune ouverture automatique de port (pas d'UPnP). La traversée NAT et le relais (phase 5) sont **optionnels et désactivés par défaut** : rien n'est publié sur un relais tant que l'utilisateur n'a pas activé l'option et renseigné l'adresse d'un relais.
- Aucune télémétrie : les statistiques restent locales.

## Relais de rendez-vous (phase 5)

Pour les connexions par Internet quand aucun des deux postes n'est joignable directement, un relais (`ruststream-relay`, auto-hébergeable) joue deux rôles bornés :

- **Rendez-vous** : l'hôte publie un **code de session à 6 caractères** ; le client le saisit pour être présenté. Ce code est un *identifiant de rendez-vous*, **pas un secret d'authentification** : le connaître ne donne accès à rien. L'hôte exige ensuite l'appairage SAS ou un appareil déjà autorisé, exactement comme en direct. Le relais expire les codes au bout de 120 s d'inactivité, refuse les collisions et n'accepte qu'un seul appareil client par session : le même appareil peut reprendre son emplacement après une coupure (voir « Reconnexion automatique »), tout autre appareil est refusé.
- **Transfert** : si la perforation NAT échoue, le relais transfère les datagrammes QUIC entre les deux postes sans jamais les interpréter. Le chiffrement et l'authentification restent de bout en bout ; côté hôte, le pair vu est l'adresse du relais (la limitation des tentatives d'appairage s'applique donc par adresse de relais, partagée entre ses utilisateurs).

Ce que le relais apprend : les adresses IP des deux postes, les codes de session, l'empreinte publique de l'hôte, et le volume/horaires du trafic transféré. Il ne stocke rien sur disque. **Recommandation : auto-héberger son relais** (une commande, sur un VPS par exemple) plutôt que d'utiliser celui d'un tiers. Le transfert est plafonné par session (taille et débit) pour que le relais ne serve pas d'amplificateur de trafic.

## Reconnexion automatique (phase 5)

Quand une session établie meurt d'une perte réseau, le client se reconnecte seul (backoff exponentiel plafonné, fenêtre totale de 5 minutes, annulable à tout moment par l'utilisateur). La reconnexion ne change rien à l'authentification :

- **Ce qui est vérifié** : exactement la même chose qu'à la première connexion — TLS mutuel avec preuve de possession des deux clés privées, empreinte de l'hôte épinglée côté client, liste de confiance côté hôte. C'est cette preuve cryptographique qui dispense de refaire la comparaison SAS humaine pour un appareil **déjà appairé**.
- **Ce qui n'est jamais contourné** : un appareil inconnu ou révoqué repasse toujours par l'appairage SAS complet avec double confirmation humaine, reconnexion ou pas. La reconnexion ne retente d'ailleurs que les pertes réseau : un refus de l'hôte, une incohérence d'appairage ou une fin de session décidée par l'hôte arrêtent tout.
- **Côté relais** : le client reprend son emplacement de rendez-vous en se ré-annonçant avec son empreinte publique (le relais refuse tout autre appareil pour ce code). Un tiers qui connaîtrait le code *et* usurperait cette empreinte publique pourrait au pire déloger le client légitime de son emplacement (déni de service sur le rendez-vous) ; il ne peut ni se faire passer pour lui — la poignée TLS échouerait — ni lire le trafic.
- **État d'entrée** : à la coupure, l'hôte relâche toutes les entrées injectées (touches, boutons, manettes virtuelles débranchées) ; à la reconnexion, le client repart d'un état neutre et aucune entrée saisie pendant la coupure n'est rejouée.

## Journaux

Les journaux (`tracing`) ne contiennent ni clé, ni contenu d'écran, ni frappe clavier. Les empreintes sont affichées sous forme courte.

## Pilotes (phase 4)

Aucun pilote n'est installé aujourd'hui. Règles qui s'appliqueront : jamais de désactivation de Secure Boot ni de la signature des pilotes, aucun pilote expérimental installé automatiquement, consentement explicite, risques d'écran bleu documentés, procédure de désinstallation et de récupération.

## Signaler une vulnérabilité

Merci d'utiliser les « Security advisories » privés de GitHub sur https://github.com/dorianskyfr/RustStream/security/advisories plutôt qu'une issue publique.

## Limites actuelles

- La clé est protégée par DPAPI du compte utilisateur : un logiciel malveillant exécuté sous ce compte peut la lire.
- Aucun audit de sécurité externe n'a encore été réalisé.
