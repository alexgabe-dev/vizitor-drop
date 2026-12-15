# vizitor-drop

Kis asztali ablak. Ráhúzod a fájlokat, és felmennek a
[vizitor tárhely](https://tarhely.vizitor.hu) Saját meghajtójára, „Új” jelöléssel.
A rendszerezés a webes felületen történik.

- **Ráhúzás:** fájlok és mappák (a mappák tartalma kerül fel, a rejtett fájlok nélkül).
- **Kattintás a mezőre:** fájlválasztó.
- **Lista:** állapot és haladás fájlonként; a hibásak az „Újra” gombbal újraküldhetők.
- **Tálcaikon:** Windowson nincs gombja a tálcán, a rejtett ikonok (^) között érhető el. A kis méret és a bezárás is csak elrejti, onnan egy kattintással visszajön.
- **Gombostű:** mindig felül marad.
- **⋯ menü vagy tálcaikon:** tárhely megnyitása, indítás bejelentkezéskor, ki- és bejelentkezés, kilépés.
- **Parancssorból:** `vizitor-drop fájl1 fájl2…`. Ha már fut, a futó példány tölti fel.

## Telepítés

Windowson:

```powershell
winget install vizitor.drop
```

macOS-en és Windowson a telepítő a [Releases](https://github.com/alexgabe-dev/vizitor-drop/releases)
oldalról is letölthető.

## Bejelentkezés

Első indításkor a böngészőben jóvá kell hagyni a tulajdonosi jelszóval (és ha be van
kapcsolva, a második lépéssel). Az app a jelszót nem látja. Csak feltöltési jogot kap:
a meglévő fájlokat nem látja, nem módosíthatja. A kapcsolat a tárhely Napló oldalán,
a bejelentkezett eszközök között „Asztali feltöltő” néven látszik, és ott megszüntethető.
A frissítő token macOS-en a Kulcskarikába, Windowson a Hitelesítőadat-kezelőbe kerül.

A tárhely backendjén `MCP_ENABLED=true` kell (ugyanaz az OAuth-szerver szolgálja ki,
mint az MI-csatlakozót).

## Fejlesztés

Rust (Tauri 2). A felület a `ui/` mappában van: sima HTML, CSS és JS, build lépés nélkül.

```bash
cargo install tauri-cli --version '^2' --locked
cargo tauri dev
```

Másik szerverrel: `VIZITOR_API=http://127.0.0.1:3001 cargo tauri dev`.

Telepítőcsomag:

```bash
cargo tauri build                                   # Windows: .exe telepítő
cargo tauri build --target universal-apple-darwin   # macOS: .dmg (Apple Silicon + Intel)
```

GitHubon az **Actions → build → Run workflow** mindkettőt elkészíti (letölthető fájlként a futás oldalán).

## Kiadás és WinGet

1. Emeld a verziót a `src-tauri/tauri.conf.json` és a `src-tauri/Cargo.toml` fájlban (pl. `1.0.1`).
2. GitHubon **Releases → Draft a new release**, új címke `v1.0.1`, majd Publish
   (vagy `git tag v1.0.1 && git push origin v1.0.1`).
3. A workflow megépíti a telepítőket, GitHub Release-t készít belőlük, majd a `winget/`
   mappa sablonjaiból kitölti a WinGet-manifesteket (verzió, letöltési cím, SHA-256), és
   pull requestet nyit a `microsoft/winget-pkgs` repóba.

A beküldéshez egy `WINGET_TOKEN` titok kell a repó Settings → Secrets → Actions oldalán:
klasszikus personal access token `public_repo` joggal. Ennek a fióknak a nevén készül a
`winget-pkgs` fork és a pull request. Token nélkül a manifestek a futás `winget-manifests`
fájljai között vannak, és kézzel is beküldhetők. A Microsoft ellenőrzése után (általában
1–3 nap) jelenik meg a `winget install vizitor.drop` alatt.
A csomag nincs kódaláírással ellátva, ezért Windowson a SmartScreen figyelmeztet
(„További információ” → „Futtatás mindenképp”), macOS-en első alkalommal jobb klikk → Megnyitás.
Aláírással (pl. Azure Trusted Signing) ez megszűnik.

## Felépítés

| Fájl | Szerep |
| --- | --- |
| `src-tauri/src/lib.rs` | Ablak, menü, tálcaikon, parancsok a felülethez |
| `src-tauri/src/auth.rs` | OAuth (PKCE, loopback), tokenfrissítés, tárolás |
| `src-tauri/src/upload.rs` | Feltöltési sor: darabolás, SHA-256, újrapróbálás |
| `ui/` | Az ablak felülete és az animációk |
