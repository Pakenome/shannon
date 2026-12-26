<p align="center">
  <img src="assets/logo.svg" alt="Logo do NoetherDB" width="200">
</p>

<h1 align="center">NoetherDB</h1>

<p align="center">Banco key-value ordenado em Rust, focado em latência p99 baixa e segurança desde o início.</p>

<p align="center"><a href="https://pakenome.github.io/NoetherDB/pt/"><b>Veja como ele funciona no site</b></a></p>

<p align="center"><a href="https://github.com/Pakenome/NoetherDB/actions/workflows/ci.yml"><img src="https://github.com/Pakenome/NoetherDB/actions/workflows/ci.yml/badge.svg?branch=main" alt="Estado do CI"></a></p>

<p align="center"><a href="README.md">English</a> · <b>Português</b></p>

> **Status: em desenvolvimento, não usar em produção.**
> O storage funciona como biblioteca Rust. O servidor ainda não existe, então não há acesso pela rede, nem login ou permissões. O formato em disco ainda pode mudar.

## O que já funciona

- `get`, `put`, `delete` e buscas por intervalo na ordem das chaves, com namespaces separados.
- Uma escrita só é confirmada depois de estar durável, e as leituras só devolvem dados duráveis.
- Depois de uma queda, o banco se recupera pelo log. Se percebe que dados confirmados foram danificados, ele se recusa a abrir em vez de esconder a perda.
- Com pouco espaço livre no disco, as escritas são recusadas e as leituras continuam. O [design](docs/design.pt-BR.md#d9-checkpoint-contínuo-e-espaço-em-disco) explica os limites.
- Nenhum `unsafe` no código do próprio projeto.

Os testes comparam o banco com um modelo simples em quedas simuladas, falhas de disco e uso concorrente. Uma queda de energia real não foi testada, e ainda não há números de desempenho: p99 baixo é o objetivo, não um resultado medido.

## Como experimentar o storage

Ele não está no crates.io. Adicione a partir deste repositório:

```toml
[dependencies]
noether-storage = { git = "https://github.com/Pakenome/NoetherDB" }
```

```rust,no_run
use std::ops::Bound;
use noether_storage::{Db, Options, Result};

fn main() -> Result<()> {
    let db = Db::open("my-data", Options::default())?;
    let users = match db.namespace(b"users")? {
        Some(users) => users,
        None => db.create_namespace(b"users")?,
    };

    // Só retorna depois que os dados estão duráveis.
    users.put(b"ana", b"1")?;
    users.put(b"bia", b"2")?;
    assert_eq!(users.get(b"ana")?, Some(b"1".to_vec()));

    // Até 100 itens e 1 MiB, na ordem das chaves.
    let page = users.range_scan(Bound::Included(b"a"), Bound::Unbounded, 100, 1 << 20)?;
    for (key, value) in &page.items {
        println!("{} bytes, {} bytes", key.len(), value.len());
    }

    db.close()
}
```

Uma chave tem até 512 bytes e um valor, até 64 KiB. Por padrão, o banco mantém 256 MiB livres no disco e usa até 256 MiB de memória para páginas.

## Próximos passos

1. Medir a latência do storage.
2. O servidor: protocolo binário, TLS, login e permissões por namespace.
3. As [partes do storage que ainda faltam](docs/design.pt-BR.md#partes-do-storage-que-ainda-faltam).

## Documentos

- [Design](docs/design.pt-BR.md): decisões de arquitetura e seus motivos
- [Modelo de ameaças](docs/threat-model.pt-BR.md): o que protegemos e o que fica fora do escopo
- [Segurança](SECURITY.pt-BR.md): como reportar uma vulnerabilidade
- [Como contribuir](CONTRIBUTING.pt-BR.md)

## Crates

| Crate | Papel | Estado |
| --- | --- | --- |
| `noether-storage` | B+ tree paginada em arquivo, com cache de páginas | Implementado, com [partes faltando](docs/design.pt-BR.md#partes-do-storage-que-ainda-faltam) |
| `noether-wal` | Write-ahead log com CRC32 e fsync em lote | Implementado |
| `noether-server` | Protocolo TCP binário e TLS via rustls | Planejado |
| `noether-bench` | Gerador de carga em taxa constante | Mede o storage; pela rede, planejado |

## Licença

Licenciado sob [MIT](LICENSE-MIT) ou [Apache-2.0](LICENSE-APACHE), à sua escolha.
