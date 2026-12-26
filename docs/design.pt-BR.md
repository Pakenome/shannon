# Design do NoetherDB

[English](design.md) · **Português**

Status: **proposta em revisão**. O WAL e o storage (D1 a D9 e a interface de disco de D16) estão implementados, exceto as [partes listadas abaixo](#partes-do-storage-que-ainda-faltam).

O NoetherDB é um banco key-value ordenado, com foco em latência p99 baixa sob alta concorrência e segurança desde o início. O [modelo de ameaças](threat-model.pt-BR.md) complementa este documento.

## Escopo da fase 1

| Operação | Comportamento |
| --- | --- |
| `get(key)` | Devolve o valor ou "não encontrado" |
| `put(key, value)` | Insere ou substitui |
| `delete(key)` | Remove; a resposta é a mesma se a chave não existia |
| `range_scan(start, end, limit)` | Intervalo em ordem de bytes; `limit` é obrigatório |

Chaves e valores são bytes sem interpretação. Chave vazia é inválida.

Regras do `range_scan`:

- `start` e `end` são opcionais. Sem `start`, começa na primeira chave; sem `end`, vai até a última.
- Cada limite informa se inclui ou exclui a própria chave. O padrão é incluir `start` e excluir `end`.
- `limit` igual a zero ou acima do teto é erro. Intervalo vazio ou invertido devolve uma lista vazia.

`delete` não informa se a chave existia porque isso revelaria dados a quem só tem permissão de escrita.

Fora do escopo: SQL, replicação, transações com várias operações, criptografia em repouso (fase 2) e integração com KMS.

## Visão geral

```text
cliente ──TCP/TLS──> noether-server ──> noether-storage ──> noether-wal
                     protocolo,         B+ tree, cache,     log, CRC32,
                     autenticação,      checkpoint,         fsync em lote
                     autorização        recuperação
noether-bench ─────> (gera carga pela rede, como um cliente comum)
```

As dependências seguem um só sentido. O storage não conhece rede nem usuários, e o WAL não conhece a árvore.

## Decisões

### D1. B+ tree em páginas de 4 KiB

- **Decisão:** B+ tree em arquivo, com slotted pages de 4 KiB. Valores grandes vão para páginas de overflow.
- **Motivo:** leituras têm custo previsível e scans são ordenados. Uma LSM-tree escreveria mais rápido, mas a compactação em segundo plano disputa disco e costuma aparecer na cauda da latência.
- **Custo:** escrita aleatória e amplificação de escrita maiores que as de uma LSM.

Cada página leva tipo, identificador, LSN da última alteração e CRC32. O identificador detecta página gravada no lugar errado.

Um valor em overflow nunca é alterado no lugar: um novo valor usa páginas novas. Cada página de overflow guarda a identificação da escrita que a criou. A primeira lista as outras. Para não se repetir depois de reiniciar, cada identificação combina um número aleatório de 64 bits, sorteado ao abrir o banco, com um contador. Se a leitura encontrar uma identificação diferente da esperada, ela recomeça, então nunca mistura partes de dois valores.

Páginas de bitmap registram quais páginas estão em uso. Só operações que adicionam ou liberam páginas passam por elas, uma por vez, em um trecho curto e sem I/O.

### D2. Uma árvore por namespace

- **Decisão:** cada namespace tem sua própria árvore. A página raiz de cada árvore não muda de lugar: quando a raiz se divide, o conteúdo desce para páginas novas.
- **Motivo:** um scan não consegue atravessar para outro namespace, nem por erro de cálculo de prefixo. A raiz fixa dispensa um latch extra para o ponteiro da raiz.

### D3. Latches por página, sempre de cima para baixo

- **Decisão:** latch coupling. A leitura usa latches compartilhados. A escrita desce com latches compartilhados e pega o exclusivo só na folha. Se a folha precisar ser dividida ou removida, a descida recomeça com latches exclusivos, liberando os ancestrais assim que ficam seguros.
- **Motivo:** quase todas as escritas afetam só a folha, então a raiz não vira gargalo. A ordem única de aquisição evita deadlock.
- **Regra:** nenhum latch de página é mantido durante leitura de disco, `fsync` ou `.await`. Se a página não está no cache, a operação solta os latches, carrega a página e recomeça a descida.

Não há lock global da árvore. Restam dois pontos compartilhados: a tabela do cache, dividida em partições, e a reserva de posição no WAL, que é uma seção crítica curta. Os dois serão medidos.

### D4. Scan sem ponteiros entre folhas

- **Decisão:** ao terminar uma folha, o scan desce de novo a partir do limite superior dela.
- **Motivo:** ponteiros entre irmãs exigiriam latches laterais, o que quebra a ordem de D3 e complica a remoção de páginas.
- **Custo:** uma descida a mais por folha, normalmente toda em cache.

### D5. Consistência

- `get`, `put` e `delete` são atômicos e linearizáveis por chave.
- **Leitura só de dado durável.** Se a folha lida tem uma alteração que ainda espera o `fsync`, a resposta espera junto. As páginas acima da folha também contam, porque a remoção de uma folha só altera elas. Isso vale também para "não encontrado" e para cada folha de um scan.
  - **Motivo:** ninguém age com base em um dado que sumiria em uma queda.
  - **Custo:** o p99 de leitura pode subir em páginas muito escritas. Será medido.
- `range_scan` **não é um snapshot**. Cada folha é lida de forma consistente, mas escritas concorrentes podem aparecer em uma parte do resultado e não em outra. Uma chave que existe durante todo o scan, dentro do intervalo e do `limit`, aparece exatamente uma vez.
  - **Motivo:** snapshot exige MVCC, com versões antigas e coleta de lixo. Fica para uma fase futura.

### D6. WAL somente com redo

- **Decisão:** toda alteração entra no WAL antes de chegar ao arquivo de dados. Cada operação gera um único registro, mesmo quando divide várias páginas. O registro vale inteiro ou não vale.
- **Motivo:** sem transações de várias operações, não há o que desfazer. O registro traz os bytes que mudaram em cada página e o LSN anterior dela. Assim, a recuperação não precisa conhecer a árvore e recusa um registro que não combina com a página.
- **Páginas parciais:** uma queda pode deixar uma página de 4 KiB escrita pela metade. Por isso, a primeira alteração de cada página depois do **início** de um checkpoint (D9) grava a página inteira no WAL. Essa verificação é refeita ao reservar a posição no log, para que um checkpoint iniciado no mesmo instante não seja ignorado.

### D7. Confirmação só depois do fsync, em lote

- **Decisão:** o cliente recebe "ok" somente depois que o registro está durável. As escritas que chegam durante um `fsync` entram juntas no próximo lote. Há um só lote em gravação por vez, sem espera artificial para enchê-lo.
- **Motivo:** divide o custo do `fsync` entre clientes sem somar atraso quando a carga é baixa.
- **Falha de escrita ou de `fsync` no WAL:** o banco para de aceitar operações e exige reinício. Repetir o `fsync` não é seguro, porque o sistema operacional pode já ter descartado os dados.
- **Escrita sem resposta:** se a conexão cair ou o banco parar antes do "ok", o resultado é **desconhecido**. A escrita pode aparecer ou não depois do reinício. Repetir um `put` ou `delete` idêntico é seguro se não houver outro cliente escrevendo na mesma chave.

### D8. Recuperação que não esconde corrupção

Formato do log:

- O WAL é dividido em segmentos numerados, que não são reutilizados.
- Cada lote começa em um múltiplo de 4 KiB. O cabeçalho traz uma marca fixa, o identificador aleatório do banco, o segmento, um número de sequência, o tamanho e o CRC32 do cabeçalho e dos registros. O layout exato está em `crates/noether-wal/src/format.rs`.
- Um registro tem até 1 MiB e um lote, até 4 MiB. Quando o próximo lote está cheio, novas escritas esperam.

Recuperação:

- **Decisão:** a leitura para no primeiro lote inválido. O banco se recusa a iniciar se algo mostrar que não foi uma única escrita interrompida: outro segmento depois dele, mais bytes do que o lote ocuparia ou o cabeçalho de um lote posterior em um dos próximos múltiplos de 4 KiB.
- **Motivo:** um lote só é gravado, e um segmento só é criado, depois que tudo antes dele está durável (D7). Portanto, qualquer coisa depois do trecho inválido prova que ele já tinha sido confirmado. Truncar em silêncio perderia dados.
- **Final incompleto:** fora desses casos, o trecho é tratado como interrupção normal. Ele é descartado de forma durável, com aviso no log, antes de aceitar escritas.
- **Limite:** corrupção no último lote confirmado é indistinguível de um final incompleto e perde esse lote, com aviso. O mesmo acontece com os últimos lotes, até 4 MiB no total, se todos os cabeçalhos deles estiverem danificados. Se o fim do log sumir, como um último segmento apagado, a perda só é percebida quando alcança o ponto de redo.
- **Verificação no storage:** depois de um corte, as posições (LSNs) são reutilizadas. Antes de aceitar escritas, o storage verifica que nenhuma página tem LSN além do fim do log. Se tiver, o lote cortado já tinha sido confirmado, e o banco se recusa a iniciar. Isso lê o arquivo de dados inteiro, então só acontece depois de uma queda: um desligamento normal registra onde o log termina.

- **Identificador secreto:** o identificador do banco nunca sai do servidor. Sem ele, um usuário não consegue guardar bytes que a recuperação confundiria com um lote.
- **Depois de um `fsync` com falha:** o último lote pode existir só no cache do sistema. A recuperação o grava de novo antes de aceitar escritas.

O alinhamento permite achar o próximo lote mesmo com o tamanho corrompido. O custo é o espaço de preenchimento em lotes pequenos.

### D9. Checkpoint contínuo e espaço em disco

- **Início:** o checkpoint registra a posição atual do WAL, chamada ponto de redo.
- **Durante:** as páginas que já estavam alteradas nesse ponto são gravadas aos poucos, com ritmo limitado. Uma página só vai para o disco depois que o WAL está durável até o LSN dela.
- **Fim:** após o `fsync` do arquivo de dados, o ponto de redo é gravado de forma durável, em um de dois slots alternados do arquivo de controle. Só então os segmentos anteriores a ele podem ser apagados. A recuperação sempre começa no último checkpoint **concluído**. Esse `fsync` usa um handle próprio do arquivo de dados: o Windows executa uma operação por vez em cada handle, então, em um handle compartilhado, o `fsync` seguraria as leituras de páginas.
- **Motivo:** gravar tudo de uma vez cria picos de latência.

Limites de espaço:

- O WAL tem um tamanho máximo. Perto dele, o checkpoint acelera e as escritas novas são desaceleradas.
- O banco mantém uma reserva de espaço livre, nos discos dos dados e do WAL. As leituras nunca dependem dela. Com menos espaço livre que:
  - **a reserva,** o arquivo de dados para de crescer. Um `put` que precisa de página nova devolve `DISK_FULL`, a não ser que um `delete` tenha liberado uma;
  - **metade dela,** todo `put` devolve `DISK_FULL`;
  - **um quarto dela,** o `delete` também, porque ele também escreve no WAL. O último quarto é para as escritas que já estão a caminho.
- Antes de recusar por falta de espaço para o WAL, a escrita espera um checkpoint, se houver segmentos antigos para remover. O segmento em uso não pode ser removido, então ele é limitado a 1/16 da reserva.
- Uma thread pergunta o espaço livre ao sistema, porque isso pode levar milissegundos. Uma escrita só pergunta quando a última resposta está velha demais ou a recusaria.
- Escritas em andamento contam como espaço já usado, porque o sistema pode ainda não saber delas. Cada uma conta como 128 KiB, então, com muitas ao mesmo tempo, as recusas podem começar um pouco antes.
- **O arquivo cresce antes de as páginas novas serem usadas**, com zeros de verdade. Assim, um checkpoint nunca precisa de mais espaço, e a falta dele durante o crescimento só recusa aquela escrita. A exceção é uma queda que perde o crescimento: o banco só abre quando houver espaço para repeti-lo.
  - **Custo:** cada página nova é gravada duas vezes, e uma escrita a cada 64 páginas novas espera por 256 KiB.
- **Limite:** se outros programas usarem toda a reserva entre duas checagens (a cada 100 ms, ou 500 ms no pior caso), uma escrita no WAL pode falhar. Isso para o banco, inclusive leituras, até ele ser reaberto. Dados confirmados não se perdem. Sistemas de arquivos que copiam ao escrever, como Btrfs e ZFS, ou que comprimem, também podem precisar de espaço para regravar uma página.
- Cada namespace pode ter uma cota de bytes.

Uma folha é liberada só quando fica vazia. É mais simples que juntar páginas, mas pode desperdiçar espaço após muitos `delete`.

#### Partes do storage que ainda faltam

- Desacelerar as escritas perto do limite do WAL. Hoje, elas só param no limite, até o checkpoint terminar.
- Cotas e remoção de namespaces.
- Esperar a durabilidade sem prender a thread (D10).

### D10. Tokio na rede, threads próprias no storage

- **Decisão:** Tokio cuida das conexões. O acesso ao storage roda em um conjunto fixo de threads, com fila limitada. Fila cheia devolve `BUSY`.
- **Sem thread presa no fsync:** depois de colocar o registro no WAL, a thread fica livre. A resposta sai quando o log avisa que o registro está durável. A espera de D5 funciona do mesmo modo.
- **Divisão justa:** cada usuário ocupa no máximo uma parte da fila, e cada conexão tem um teto de requisições em andamento.
- **Motivo:** I/O de disco bloqueante dentro do Tokio atrasaria conexões sem relação com ele. Uma fila sem limite trocaria erro visível por latência crescente.

### D11. Protocolo binário com limites explícitos

- **Decisão:** cada frame traz tamanho, versão, operação, identificador da requisição e, nas operações de dados, o namespace.
- O tamanho do frame é validado antes de reservar memória para ele. Os tamanhos de chave e valor são validados dentro do frame, antes de qualquer cópia.
- Namespace inexistente e namespace sem permissão devolvem o mesmo erro.

| Limite | Padrão |
| --- | --- |
| Chave | 512 bytes |
| Valor | 64 KiB |
| Frame antes da autenticação | 4 KiB |
| Frame depois da autenticação | 128 KiB |
| `limit` do scan | 1.000 itens |
| Conexões no total / por IP | 1.024 / 64 |
| Requisições em andamento por conexão | 32 |
| Fila do storage / parte máxima por usuário | 1.024 / 256 |
| Prazo para TLS e login | 5 s |
| Prazo para receber um frame iniciado | 10 s |
| Prazo para o cliente receber a resposta | 10 s |
| Conexão ociosa | 5 min |
| WAL | 1 GiB |
| Reserva de espaço livre | 256 MiB |
| Cache de páginas | 256 MiB |

Os limites de chave, valor, frame e scan são fixos na fase 1. Os demais são configuráveis, e nenhum pode ser desligado. São pontos de partida, a rever com medições.

A resposta de um scan também respeita o tamanho do frame e pode trazer menos itens que o pedido, com a chave de continuação. O limite de 512 bytes garante vários separadores por página interna.

### D12. Seguro por padrão

- O servidor escuta em `127.0.0.1`. Outra interface exige uma flag explícita **e** TLS configurado. Sem os dois, ele não inicia.
- **TLS em localhost** é opcional, mas recomendado em máquinas compartilhadas: sem ele, o cliente não tem como saber se fala com o servidor verdadeiro. O cliente só envia senha sem TLS se quem o usa pedir isso explicitamente.
- Não há usuário ou senha padrão. Um comando de inicialização cria a primeira credencial e lê a senha do terminal ou de um arquivo, nunca de argumento de linha de comando.
- Sem credencial criada, o servidor não inicia e explica o que falta.
- **Pasta de dados:** no Linux e no macOS, é criada com acesso só para o dono, e o servidor não inicia se grupo ou outros tiverem acesso. No Windows, a fase 1 não verifica as permissões: o servidor avisa isso ao iniciar, e a pasta padrão fica dentro do perfil do usuário.
- TLS usa rustls, sem OpenSSL. O provedor criptográfico proposto é `ring`.

### D13. Autenticação e autorização

Senhas e login:

- Senhas usam Argon2id, com sal por usuário. Parâmetros iniciais: 19 MiB, 2 iterações, 1 via. A comparação é a da própria crate, em tempo constante.
- Há no máximo 4 verificações simultâneas, sendo até 2 por IP, e uma fila de 64 logins. Cada conexão tenta um login por vez.
- Depois de 5 falhas do mesmo usuário a partir do mesmo IP, cada nova tentativa espera mais, até 30 s. Não há bloqueio permanente, para que um atacante não tranque a conta de outra pessoa.
- Usuário inexistente também passa por uma verificação, para que o tempo de resposta não revele quais nomes existem.

Permissões:

| Papel | Pode |
| --- | --- |
| Leitura em um namespace | `get` e `range_scan` |
| Escrita em um namespace | `put` e `delete` |
| Administração de um namespace | Conceder e retirar leitura e escrita naquele namespace |
| Administração do servidor | Criar e remover usuários e namespaces, definir cotas e nomear administradores de namespace |

- O padrão é negar. Nenhum papel de administração inclui ler ou escrever dados.
- Um administrador pode conceder acesso a si mesmo. Impedir isso seria ilusório, porque ele poderia usar outra conta. Por isso, toda mudança de permissão é explícita e registrada: quem fez, para quem, em qual namespace e quando.
- A primeira credencial é de administração do servidor. O último administrador do servidor não pode ser removido.
- A checagem fica em um só ponto, antes de a requisição chegar ao storage.
- Credenciais ficam em uma área interna, inacessível pela API de dados.

### D14. Dados sensíveis em memória e nos logs

- Senhas e chaves usam tipos com `zeroize`. Isso reduz a exposição, mas não alcança cópias feitas pelo sistema operacional, como swap.
- Os tipos sensíveis não implementam `Debug` com conteúdo. Logs registram operação, tamanho, duração e resultado, nunca chaves, valores ou credenciais.

### D15. `unsafe` restrito

- Todos os crates proíbem `unsafe` no `Cargo.toml`, o que cobre bibliotecas, executáveis e testes. Se uma medição um dia justificar, só `noether-storage` poderá usá-lo, e cada bloco precisa de um comentário `SAFETY` com a justificativa e a invariante. O clippy cobra o comentário.

### D16. Partes substituíveis para teste

- **Decisão:** o acesso a disco do WAL e do storage passa por uma interface própria. O relógio usado em prazos também. O parser do protocolo e a validação da configuração são funções sem I/O.
- **Motivo:** só assim é possível simular corte no meio de uma escrita, falha de `fsync`, disco cheio e perda do que ainda não era durável. Incluir isso depois seria caro.

## Testes e medição

- `proptest` compara sequências de operações com um `BTreeMap`.
- Testes de queda interrompem a escrita em pontos variados e verificam a recuperação.
- Testes de autorização confirmam a negação para cada operação.
- Testes com entradas maliciosas e `cargo-fuzz` cobrem o parser do protocolo.
- `criterion` mede as operações isoladas.
- `noether-bench` gera carga em taxa constante e conta a latência a partir do horário **planejado** de envio. Assim, uma pausa do servidor aparece no resultado em vez de reduzir a carga. Reporta p50, p99 e p99.9. Enquanto o servidor não existe, ele mede o storage direto, no mesmo processo.

Nenhum número de desempenho será publicado sem medição reproduzível.

## Questões em aberto

1. **Meta de p99.** Falta definir operação, taxa, dataset e hardware de referência. A primeira medição serve de base.
2. **Permissões da pasta no Windows.** Como verificar as ACLs sem `unsafe` no servidor.
