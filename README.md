# Vultrite Proxy

Proxy Minecraft de alta performance e segurança escrito em **Rust** (estilo Velocity), projetado para trabalhar em conjunto com servidores **Vultrite** (e compatível com Paper/Purpur via Velocity Modern Forwarding).

## Recursos

- **Ultra-rápido e leve:** Tokio assíncrono + alocador global `mimalloc` + `TCP_NODELAY` + bridge bidirecional zero-overhead (`tokio::io::copy_bidirectional`).
- **Compatível com Vultrite (Velocity Modern Forwarding):** Assinatura criptográfica **HMAC-SHA256** no canal `velocity:player_info` (versão 1), repassando IP real, UUID e perfil do jogador com segurança.
- **Segurança na borda (Anti-DDoS / Anti-Flood):**
  - Rate limit de conexões por segundo por IP.
  - Limite de conexões simultâneas por IP (com liberação automática via RAII guard).
  - Timeout de handshake e limite máximo de tamanho de pacote.
- **Roteamento flexível:** Múltiplos servidores backend (`lobby`, `survival`, etc.), ordem de fallback (`try_order`) e `forced_hosts` por domínio.
- **Multi-versão no Status Ping:** Responde verde na lista de servidores para qualquer versão suportada pelo backend Vultrite.

## Como Configurar com o Vultrite

1. Rode o proxy uma vez para gerar o arquivo `proxy.toml` (um `forwarding_secret` aleatório seguro será criado automaticamente):
   ```sh
   cargo run --release
   ```
2. Copie o valor de `forwarding_secret` do `proxy.toml` e configure no `vultrite.toml` do seu servidor backend Vultrite:
   ```toml
   [networking.proxy.velocity]
   enabled = true
   secret = "COLE_O_MESMO_SECRET_AQUI"
   ```
3. Certifique-se de que o backend Vultrite esteja na porta configurada em `[servers]` do `proxy.toml` (ex: `lobby = "127.0.0.1:25565"`) e conecte no Minecraft pelo endereço do proxy (`127.0.0.1:25577`).

## Como Compilar

```sh
cargo build --release
```
O binário final será gerado em `target/release/vultrite-proxy.exe`.

## Servidores Java e Bedrock

Cadastre os endereços das duas edições no mesmo servidor. Uma edição pode ser omitida quando o backend não oferece suporte a ela.

```toml
bind_address = "0.0.0.0:25565"
try_order = ["lobby", "survival"]

[servers.lobby]
java = "127.0.0.1:25566"
bedrock = "127.0.0.1:19133"

[servers.survival]
java = "127.0.0.1:25567"
bedrock = "127.0.0.1:19134"

[bedrock]
enabled = true
bind_address = "0.0.0.0:19132"
session_timeout_secs = 60
```

Java usa `forced_hosts` e `try_order`, ignorando servidores sem endereço Java. Bedrock seleciona o primeiro endereço Bedrock em `try_order` ao iniciar, usando o mesmo destino para TCP signaling e UDP. O encaminhamento Bedrock atual não oferece fallback de sessão, roteamento por domínio nem troca de servidor durante a conexão. Cadastrar vários destinos permite escolher o destino inicial alterando `try_order` e reiniciando o proxy.

No backend Vultrite, anuncie o IP público do proxy e a porta UDP que o jogador usa. Isso também vale quando o proxy e o backend usam portas diferentes. O proxy encaminha a resposta de sinalização completa, incluindo o endereço anunciado pelo backend.

```toml
# vultrite.toml do backend
[networking.nethernet]
external_ip = "203.0.113.7"
external_port = 19132
```

Use o IP público real no lugar do IP de exemplo e libere a porta Bedrock do proxy em TCP e UDP.

O formato antigo `[servers] lobby = "host:porta"` continua aceito como Java. O antigo `[bedrock].backend_address` é usado apenas quando nenhum servidor em `try_order` possui endereço Bedrock. Se Bedrock estiver habilitado sem destino, a inicialização falha com uma mensagem de configuração.
