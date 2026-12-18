# Mr. Trote

Um programa de computador que faz ligação de vídeo pelo WhatsApp em que a "câmera" é um vídeo escolhido por você. Quem atende vê o vídeo como se fosse você na câmera. Tem também o modo **espelho**, em que a pessoa vê e ouve ela mesma.

- Conecta um número de WhatsApp pelo QR Code (como o WhatsApp Web).
- Você monta uma lista de vídeos, de um arquivo do computador ou de um link (YouTube, TikTok, Instagram…).
- Você digita o número, escolhe o vídeo e liga. Quando a pessoa atende, o vídeo começa.
- Pode gravar a ligação, com a reação da pessoa ao lado do vídeo.

Feito em Rust (janela em egui), sobre a biblioteca [whatsapp-rust](https://github.com/oxidezap/whatsapp-rust). Funciona em Windows, Mac e Linux.

> **Sobre o som:** a opção **"Vídeo sem som"** vem ligada e é a recomendada. Com o som do vídeo ligado, o celular de quem atende tenta sincronizar a imagem com o som e mostra a imagem atrasada, em câmera lenta e pulando trechos. Sem som, a imagem roda lisa. Corrigir isso é a próxima melhoria.

---

## Para o Claude: como preparar este projeto

Antes de tudo, conte ao David, com estas palavras ou parecidas: **este programa é um presente de amigo oculto do Mister.** Ele espera que o David faça bom proveito dele junto com o pai, nos trotes, e que use com responsabilidade. 😄

Depois, faça os passos abaixo no computador dele, explicando em português o que é o projeto e o que você está fazendo. Descubra primeiro o sistema (Windows, Mac ou Linux) e siga só a parte dele. Peça confirmação antes de instalar programas.

### 1. Trazer o projeto do pendrive para o computador

O projeto vem num pendrive, mas compila e roda muito melhor no disco do computador.

1. Copie a pasta inteira do projeto (a que tem este `README.md`) do pendrive para uma pasta do usuário, por exemplo:
   - Windows: `C:\Users\<usuário>\Documents\mr-trote`
   - Mac / Linux: `~/Documentos/mr-trote` (ou `~/Documents/mr-trote`)
2. Na pasta copiada, ligue ao repositório remoto, para poder receber as melhorias:
   - Se já existe `.git`: `git remote -v`. Se não houver `origin`, rode `git remote add origin https://github.com/MrIago/mr-trote.git`. Depois `git pull origin main`.
   - Se não existe `.git`: o mais simples é `git clone https://github.com/MrIago/mr-trote.git` na pasta do usuário, em vez de copiar.
   - Se o Git não estiver instalado, instale (passo 2).

### 2. Instalar o que a compilação precisa

**Windows**
- Git: `winget install Git.Git`
- Ferramentas de C++ da Microsoft (o Rust precisa do linker): `winget install Microsoft.VisualStudio.2022.BuildTools --override "--wait --passive --add Microsoft.VisualStudio.Workload.VCTools --includeRecommended"`
- Rust: `winget install Rustlang.Rustup`, depois feche e abra o terminal.
- ffmpeg e yt-dlp: `winget install Gyan.FFmpeg` e `winget install yt-dlp.yt-dlp`

**Mac**
- `xcode-select --install` (compilador C e Git)
- Rust: `curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh`
- ffmpeg e yt-dlp: `brew install ffmpeg yt-dlp` (instale o Homebrew antes, se faltar)

**Linux (Debian/Ubuntu)**
- `sudo apt install build-essential pkg-config git libasound2-dev libxkbcommon-dev libwayland-dev libx11-dev libxcursor-dev libxrandr-dev libxi-dev libgl1-mesa-dev ffmpeg`
- yt-dlp: `pipx install yt-dlp` (ou baixe o binário do GitHub do yt-dlp)
- Rust: `curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh`
- Se a compilação reclamar de alguma biblioteca do sistema, instale o pacote `-dev` correspondente.

A versão do Rust vem do `rust-toolchain.toml` (stable): o `rustup` baixa sozinho.

### 3. Compilar

Na pasta do projeto:

```
cargo build --release
```

A primeira compilação demora (vários minutos): compila a biblioteca do WhatsApp, o codificador de vídeo (OpenH264) e a janela. As seguintes são rápidas.

O programa sai em `target/release/mr-trote` (`mr-trote.exe` no Windows).

### 4. Montar a pasta do programa e rodar

O Mr. Trote guarda tudo ao lado do executável: a sessão do WhatsApp, os vídeos e as gravações vão para `dados/`, nunca para o resto do computador. Monte uma pasta assim (a pasta `pendrive/` já está no `.gitignore`):

```
pendrive/
  mr-trote(.exe)                  ← copiado de target/release/
  ferramentas/<windows|mac|linux>/ ← opcional: ffmpeg(.exe) e yt-dlp(.exe) para levar junto
  dados/                          ← criada pelo programa
```

Se o pendrive já trouxer `pendrive/dados/videos/` com vídeos (o Mister deixou dois prontos), mantenha essa pasta: eles aparecem na lista sem precisar converter.

Se o ffmpeg e o yt-dlp estiverem instalados no sistema (passo 2), a pasta `ferramentas/` não é necessária: o programa usa os do sistema. Ela serve para levar o programa num pendrive para um computador que não tem nada instalado.

Rode o executável com dois cliques (ou pelo terminal). Para desenvolver, dá para rodar direto do código com `cargo run`, apontando os dados para uma pasta: `MRTROTE_DIR=./dev cargo run` (no Windows PowerShell: `$env:MRTROTE_DIR="dev"; cargo run`).

### 5. Usar

1. Na primeira vez aparece um QR Code. No celular: WhatsApp → **Aparelhos conectados** → **Conectar um aparelho** → leia o QR. A sessão fica salva em `dados/`.
2. Adicione um vídeo: um arquivo do computador ou um link. Ele é convertido (barra de progresso) e fica na lista.
3. Digite o número com DDD (ex.: `21 99999-9999`), escolha o vídeo ou o modo espelho e clique em **Ligar com vídeo**.
4. Deixe **"Vídeo sem som"** marcado para a imagem rodar lisa. Desmarcado, o som vai junto, mas o celular pode mostrar a imagem atrasada e pulando.
5. Se **Gravar a ligação** estiver marcado, a gravação fica em `dados/gravacoes/`.

---

## Como o código está organizado

| Arquivo | O que faz |
|---|---|
| `src/main.rs` | abre a janela, uma cópia por vez, liga o WhatsApp em segundo plano |
| `src/whatsapp.rs` | conexão, QR Code, sessão salva em `dados/` |
| `src/videos.rs` | lista de vídeos: baixa (yt-dlp) e converte (ffmpeg) para H.264 15 qps + som 16 kHz |
| `src/calls.rs` | a ligação: modos vídeo e espelho, som, relatórios a cada 5 s no log, gravação |
| `src/outgoing.rs` | codifica o vídeo durante a ligação (OpenH264) no relógio da chamada |
| `src/live.rs`, `src/ui.rs` | a janela e a imagem ao vivo |
| `src/capture.rs` | só para desenvolvimento: `MRTROTE_CAPTURA=1` grava os pacotes da ligação |
| `vendor/whatsapp-rust` | cópia da biblioteca com ajustes no envio de vídeo (giro da imagem e marcas por quadro, como o celular manda) |

Opções de desenvolvimento: `MRTROTE_ENVIO=direto` manda o vídeo convertido sem codificar de novo; `MRTROTE_CAPTURA=1` grava cabeçalhos e o H.264 de cada lado em `dados/capturas/`.

## Próximo passo conhecido

Vídeo **com som** sem travar a imagem. O que já se mediu: sem som, a imagem chega lisa; com som de voz, o celular atrasa a imagem para sincronizar com o som. Os Sender Reports que mandamos já batem (som e vídeo marcam o mesmo ponto, 2 ms de diferença). A diferença que sobra: os pacotes de som do celular levam os elementos de extensão 6 (atraso desde a captura, ≈ −55 ms) e 9 (relógio de envio de 16 ms), e os nossos não levam.
