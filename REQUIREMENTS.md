# WildFly Plugin — Requisitos

## Objetivo

Plugin do OpenIDEA para gerenciar instâncias do WildFly por projeto, facilitando desenvolvimento local com múltiplos projetos/versões simultâneas.

## Requisitos

### 1. Gerenciamento de versão do WildFly por projeto

- Gerenciar a versão do WildFly desejada **por projeto** (cada projeto pode usar uma versão diferente).
- Suportar múltiplos projetos simultaneamente, evitando travamentos causados por compartilhar a mesma instância.
- Listar versões disponíveis do WildFly.
- Baixar e extrair a versão selecionada em um diretório local.

### 2. Integração de Run e Debug

- Adicionar opção de **Run** para iniciar o WildFly do projeto.
- Adicionar opção de **Debug** para iniciar com suporte a depuração.
- Integrar com o fluxo de execução/depuração do OpenIDEA.

### 3. Status e deploy

- Mostrar status do servidor (parado, iniciando, rodando, erro etc.).
- Mostrar estado do deploy da aplicação.
- Exibir informações relevantes do deploy (sucesso, falha, artefato implantado).

### 4. Visualização do `server.log`

- Exibir o `server.log` em tempo real (equivalente a `tail -f`).
- Permitir filtrar o conteúdo do log (texto, nível, termo etc.).

### 5. Visualização do `queries.log`

- Exibir o `queries.log` em tempo real (equivalente a `tail -f`).
- Permitir filtrar o conteúdo do log.
- Capturar as queries do hibernate e listar, dando a opção de fazer o binding dos valores para montar a query inteira
- Poder transformar para native query (se utilizar jpql)

### 6. Configuração de inicialização

- Configurar variáveis/opções de inicialização do WildFly, como:
    - Porta(s)
    - Memória (ex.: `-Xms`, `-Xmx`)
    - Garbage Collector
    - Outras opções JVM/servidor relevantes

### 7. Lista de erros no `server.log`

- Identificar erros que ocorreram no `server.log`.
- Mostrar uma lista/resumo dos erros para facilitar navegação e diagnóstico.
