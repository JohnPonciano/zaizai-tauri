# ZaiZai Desktop (Tauri) — Windows/Linux

App desktop do ZaiZai reescrito em **Tauri (Rust)**. Um programa só, com a
mesma cara do app principal: sidebar, topbar e status sempre visíveis
(`Conectado neste PC`, `Pausado`, `Somente nuvem`). O uso no PC é 100%
local: as conversas ficam na conta/nuvem; navegador, arquivos e ferramentas
autorizados rodam nesta máquina.

> Substitui o app Electron anterior (repositório `zaizai-desktop`). O
> contrato com o backend é o mesmo — pareamento, login por código no
> navegador, sessão web por código único, WebSocket de comandos (RPC) e
> screencast do painel. Nenhuma API nova no servidor.

## O que ele faz hoje

- **Navegador local**: abre o Chrome/Edge instalado (perfil separado por
  bot, via CDP) em vez do navegador em nuvem — inclusive intranet da sua rede.
- **Arquivos**: lê, procura e escreve somente nas pastas que você liberar
  (resolução canônica anti-traversal/link, igual ao app anterior).
- **Ferramentas do sistema**: informações do PC, abrir arquivos/URLs,
  área de transferência (opt-in) e terminal (opt-in, avançado), sempre com
  as aprovações do chat para escrita/comando.
- **Onboarding explícito**: entrar na conta **não** libera o PC. Você
  escolhe pastas/recursos e confirma em "Autorizar este computador", ou
  escolhe **Usar somente a nuvem**. Pausar é um botão visível no topo, com
  banner e retomada em um clique — nada de pausa silenciosa.
- Token de pareamento no **keyring do sistema** (nunca em arquivo puro).

**Ainda não é controle visual completo do Windows**: o app não opera
qualquer programa por mouse/teclado fora do navegador do bot. Captura de
tela do PC inteiro não está nesta build.

## Desenvolvimento

Pré-requisitos: Rust stable (rustup), Node não é necessário para a UI
(estática em `ui/`), e no Windows o **Visual Studio Build Tools** com
"Desktop development with C++" (WebView2 já vem no Windows 10/11).

```bash
cargo install tauri-cli --version "^2"
cargo tauri dev        # a partir de src-tauri/ (ou: cargo tauri build)
cargo tauri build      # gera instaladores em src-tauri/target/release/bundle
```

No Linux, instale antes as libs do WebKitGTK 4.1 (`libwebkit2gtk-4.1-dev`,
`libgtk-3-dev`, `libayatana-appindicator3-dev`, `librsvg2-dev`).

## Release

Tag `v*` dispara o workflow `Release` (tauri-action) no Windows e no Linux,
publicando instalador NSIS, AppImage e `.deb`. O `CI` compila em toda PR.

Limitações conhecidas desta primeira versão Tauri: sem auto-update via
updater embutido (atualize baixando a release), sem captura de tela do PC
inteiro, abas do navegador do bot são simplificadas (uma página ativa por
bot; "nova aba" usa `window.open`).
