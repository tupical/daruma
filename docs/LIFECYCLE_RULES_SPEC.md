# Спецификация модели правил жизненного цикла (v1)

- **Статус:** v1 — маппинг сверен с кодом ядра
- **Реализация:** OSS rule engine, pre-transition hooks,
  evidence registry, inheritance (см. `crates/core`, `crates/domain`)

## 0. Принцип и анти-цели

**Телеметрия рекомендаций (2026-09-11).** Command handler сохраняет
`OperationalMetricRecorded` с именем `rule.advisory_evaluated` для каждого
эффективного правила `recommendation` при попытке перехода, включая
несовпавшее условие и удовлетворённое evidence (`triggered: false`).
Идентичность выборки: `rule_id`, `rule_revision` (updated_at определения),
`project_id`; дополнительно записываются trigger и ссылки plan/task.
Read-only `can_start` не пишет метрики. При блокировке сохраняются уже
вычисленные наблюдения; off/disabled правила не учитываются.
Gate возвращает наблюдения как данные, персистентность остаётся у ядра.
Это telemetry с обычной retention, без новых таблиц и без изменения
семантики `RuleFired`. События не содержат оценки false positive: для неё
нужна явная разметка наблюдений, отсутствие оценок не равно нулю ошибок.

Модель строго одна:

```text
событие ЖЦ → проверка правил → требование evidence → allowed | warning | blocked
```

**Анти-цель: это НЕ workflow-builder.** У правила нет действий (actions), нет
side-effects, нет цепочек «if X then do Y». Единственные выходы проверки:
`EnforcementResult` в ответе мутации, событие `RuleFired` в event log и
производная запись Violation. Любое расширение модели, добавляющее правилам
исполняемое поведение, противоречит манифесту и отклоняется на ревью.

Контракт един для OSS и Cloud: Cloud не расширяет enum'ы и не интерпретирует
поля иначе; неизвестные значения отвергаются валидацией ядра.

Чек-лист ревью на соответствие анти-цели (для будущих расширений):
(1) requirement определяет доказательство (Evidence), а не действие;
(2) у Rule нет полей actions/side_effects/webhooks;
(3) requirement не порождает вложенных команд или мутаций;
(4) проверка правила read-only — не меняет другие сущности;
(5) RuleFired (включая `decision=overridden`) — только audit-событие, не точка запуска логики;
(6) требование, удовлетворяемое состоянием (а не Evidence), обязано быть
чистым read-only предикатом над read-моделью ядра (`document_linked`,
`wip_limit`).

## 1. Типы

Нотация Rust-ориентированная; wire-формат — JSON (snake_case).

```rust
enum RuleMode { Off, Recommendation, Required }

/// Где правило ОПРЕДЕЛЕНО. Run-уровень правил не имеет:
/// run наследует effective rules своей task (или plan для plan-run).
enum RuleScope {
    Tenant,                // = workspace в Cloud (OSS self-hosted: tenant 'self-hosted')
    Project { id: ProjectId },
    Plan    { id: PlanId },
    Task    { id: TaskId },
}

struct Rule {
    id: RuleId,
    rule_key: String,        // стабильный ключ для наследования/переопределения,
                             // напр. "completion-note" или "read-architecture-md"
    title: String,
    scope: RuleScope,
    trigger: TriggerEvent,
    condition: Option<Condition>,
    requirement: Requirement,
    mode: RuleMode,
    message: String,         // что показать исполнителю при warn/block
    override_allowed: bool,  // можно ли (а) ослабить mode ниже по иерархии,
                             // (б) пройти block через force + override_reason
    enabled: bool,
    created_by: Actor, created_at: Timestamp,
    updated_by: Actor, updated_at: Timestamp,
}
```

### 1.1 TriggerEvent — таксономия v1 и маппинг на ядро

Все точки — **pre-persist гейты** в `CommandHandler` (до `persist` в
`handle()`, crates/core/src/handler.rs): для `*.created` — до записи сущности,
для `*.before_*` — до записи событий перехода.

| TriggerEvent           | Команда ядра (гейт)                                   | v1 |
|------------------------|--------------------------------------------------------|----|
| `project.created`      | `CreateProject`                                        | ✓ |
| `plan.created`         | `CreatePlan`                                           | ✓ |
| `plan.before_approve`  | `SetPlanStatus` draft→active                           | ✓ |
| `plan.before_start`    | reserved: в текущей модели совпадает с before_approve  | — |
| `task.created`         | `CreateTask` (и capture-пути, проходящие через него)   | ✓ |
| `task.before_start`    | переход status→`in_progress` ЛЮБЫМ путём: `SetStatus`, claim/drain, неявные переходы (comment intent/progress, run step, evidence, git_context — [EXECUTOR-LOOP](mcp/EXECUTOR-LOOP.md#implicit-status-transitions)) — все пути диспатчат `Command::SetStatus`, гейт в CommandHandler покрывает их; блок неявного перехода — warning, сама запись проходит | ✓ |
| `task.before_complete` | переход в терминальный статус: `SetStatus`(done) И `CompleteTask` — оба пути через один гейт | ✓ |
| `run.created`          | reserved: синоним before_execute в текущей модели      | — |
| `run.before_execute`   | `StartRun`                                             | ✓ |
| `run.before_complete`  | `CompleteRun` (также `FailRun`/`AbortRun` — без гейта, терминальные отказы не блокируются) | ✓ |
| `artifact.created`     | `RegisterArtifact` → `ArtifactRegistered`               | ✓ |
| `artifact.updated`     | `UpdateArtifact` / `CommitArtifactWrite`                 | ✓ |
| `decision.created`     | reserved: сущности Decision в ядре нет; решения v1 живут как Evidence kind=`decision_record` | — |

`reserved`-события входят в enum (валидны при создании правила), но до
реализации соответствующей точки правило на них не срабатывает; UI Cloud
помечает их как «не активно в этой версии».

### 1.2 Condition — таргетирование

Все поля опциональны; пустой condition = правило срабатывает на каждое
событие триггера в своём scope. Семантика: AND между полями, OR внутри списка.

```rust
struct Condition {
    // v1 (реализуемо на текущем ядре):
    status_from: Option<Vec<TaskStatus>>,     // для before_* переходов
    status_to:   Option<Vec<TaskStatus>>,
    priority:    Option<Vec<Priority>>,        // p0..p3
    changed_paths:  Option<Vec<GlobPattern>>,  // матчится по artifact uri,
                                               // work_lease target_uri, reserve_files
    title_prefix: Option<Vec<String>>,         // task.*: заголовок задачи начинается
                                               // с одного из префиксов (напр. "[Audit]")
    // reserved (в ядре нет носителя; включаются после появления):
    task_labels:      Option<Vec<String>>,     // reserved — у Task нет labels
    affected_modules: Option<Vec<String>>,     // reserved — нет понятия module
    artifact_kinds:   Option<Vec<String>>,     // reserved — у Artifact нет поля kind
                                               // (0036: только status); активируется
                                               // с Command-поверхностью артефактов
}
```

**Носитель task-переходов.** Событие смены статуса несёт только id задачи;
rule engine достаёт из строки задачи `project_id` (project-правила входят в
цепочку scope, §2) и заголовок для `title_prefix`, а из `plan_tasks` — все
планы, в которые задача входит. Членства, которые добавляет тот же ещё не
записанный батч (`PlanTaskAdded` в `MaterializePlan`), и родитель плана,
создаваемого этим батчем (`PlanCreated`), берутся из самого батча — проекций
на момент проверки ещё нет, поэтому `task.created`/`plan.created` под
существующим родительским планом тоже видят его правила. `RunCompleted`
несёт только id run'а — его план берётся из строки run'а.

**Reserved-политика:** reserved-поля входят в контракт (имена зарезервированы),
но правило, использующее их, отклоняется валидацией ядра v1 с понятной ошибкой —
правило не должно создавать ложное чувство защиты. Когда носитель появится в
ядре (labels, modules, artifact.kind), поля активируются без смены формата;
до этого `affected_modules` выражается через `changed_paths`.

### 1.3 Requirement и Evidence

`Requirement` — что должно быть доказано; `Evidence` — иммутабельная запись
доказательства. Соответствие типов 1:1:

| Requirement.type                | Evidence.kind                  | params (Requirement)                            |
|---------------------------------|--------------------------------|-------------------------------------------------|
| `read_artifact`                 | `document_read_ack`            | `doc_ref`, `min_version` (`latest` \| version)  |
| `create_artifact`               | `artifact_created`             | `artifact_kind`                                 |
| `impact_check`                  | `impact_assessment`            | `target`, `required_fields[]`                   |
| `decision_record`               | `decision_record`              | `required_fields[]`                             |
| `completion_note`               | `completion_note`              | `required_fields[]` (см. §1.4)                  |
| `owner_required`                | `owner_assigned`               | —                                               |
| `acceptance_criteria_required`  | `acceptance_criteria_defined`  | —                                               |
| `risk_check`                    | `risk_check_completed`         | `target`, `required_fields[]`                   |
| `document_linked`               | — (состояние документов)       | —                                               |
| `wip_limit`                     | — (состояние задач scope)      | `max_in_progress` (≥ 1)                         |

`document_linked` — исключение из 1:1: доказательство — сама привязка, а не
Evidence. Требование выполнено, если у проверяемой задачи есть ≥1 документ с
`documents.task_id` = задача (`LinkDocumentToTask` / `daruma_doc_link_task`
или `task_id` при `CreateDocument`) и статусом не `archived`. Отправлять
нечего: `unblock[]` для него несёт `note` без объекта `evidence`. Имеет смысл
на `task.before_complete`; на других триггерах без task scope не выполняется.

`wip_limit` (ADR-0015, meisei.ru `adr/0015-wip-ceiling-on-task-before-start.md`)
— WIP-потолок, второе исключение из 1:1: удовлетворённость — состояние scope,
evidence не требуется. Требование выполнено, когда число задач `in_progress`
в scope **самого правила** (tenant — все задачи воркспейса, project — задачи
проекта, plan — задачи-члены плана), не считая стартующую, строго меньше
`max_in_progress`. Считается состояние после текущего батча: задачи, которые
тот же батч уводит из `in_progress`, слот не занимают, а другие задачи,
которые он стартует в scope, — занимают (`BulkSetStatus` не проскакивает
потолок). `in_review` слот не занимает. Застрявшая `in_progress` без claim
слот занимает, пока её не переоткроют (реконсиляция, `daruma_stuck`).
Валидация ядра (`CreateRule`/`UpdateRule`): только триггер
`task.before_start`, scope не `task`, `max_in_progress ≥ 1`. Read-модель —
та же, из которой гейт уже берёт проект и планы задачи (`RuleRepo`), поэтому
третьей зависимости у `RuleEngineGate` нет и «неподключённого» режима, в
котором требование молча неудовлетворено, не бывает. `unblock[]` для него
несёт `max_in_progress`, `scope`, `in_progress_task_ids` (занятые слоты) и
`note` с тремя выходами: завершить или вернуть в `todo` занятую задачу,
переоткрыть застрявшую, либо `force` + `override_reason` при
`override_allowed`; предупреждение `recommendation` несёт тот же
`in_progress_task_ids`. Проектный scope работает, потому что гейт сам
дополняет статусный `GateCheck` проектом и планами задачи из проекции
(статусное событие несёт только `task_id`).

Evidence прохождения проверки — пара `check_passed` (meisei.ru ADR-0010; в
перечислении `EvidenceKind` её пока нет, до реализации те же ключи едут в
evidence, которого требуют правила задачи). Её `payload`, кроме
`exit_status`, `head_sha`, `duration_ms`, `artifact_ref` и ADR-0013
`runs`/`passed`/`flaps`, называет среду прогона (ADR-0016) двумя плоскими
ключами:

| Ключ | Значение |
|------|----------|
| `env_kind` | закрытый словарь `ci` \| `container` \| `host` \| `manual` |
| `env_ref` | неизменяемый id среды: `ci` — конкретный прогон (не workflow, не ветка); `container` — digest `sha256:…`, не тег; `host` — `<hostname>:<toolchain-id>`; `manual` — протокол проверки `doc_ref@version` |

Обязательность — только составом `required_fields`, отдельного требования
и нового `EvidenceKind` нет. Правило проверки, которое handoff выставляет
задаче, при `policy_snapshot.fujin_strictness = strict` включает
`env_kind`, `env_ref` (вместе с `runs`, `passed`); при `soft` (default) — не
включает, и evidence без среды засчитывается как `soft_assertion` (отчётный
признак, не статус). `rule_key` один в обоих режимах. Проект ужесточает свой
scope обычным правилом с теми же `required_fields`. Сервер проверяет только
присутствие ключей; значения (словарь, `env_ref` без `latest`/имени ветки)
— вторая фаза в policy pack, по триггеру ADR-0016.

```rust
struct Evidence {
    id: EvidenceId,
    kind: EvidenceKind,
    // привязки (минимум одна сущностная + rule опционально):
    project_id: ProjectId,
    plan_id: Option<PlanId>, task_id: Option<TaskId>, run_id: Option<RunId>,
    artifact_ref: Option<String>,
    rule_id: Option<RuleId>,        // None для evidence «впрок», вне правила
    document_version: Option<u64>,  // для document_read_ack (entity_versions)
    payload: Json,                  // required_fields → значения
    reason: String,                 // «зачем»
    actor: Actor, created_at: Timestamp,
    superseded_by: Option<EvidenceId>, // иммутабельность: только supersede
}
```

**Satisfaction (когда requirement выполнен):** существует не-superseded
Evidence с соответствующим `kind`, привязанный к проверяемой сущности
(task/plan/run) либо к её родителю по цепочке run→task→plan, у которого:
`payload` содержит все `required_fields` непустыми; для `read_artifact` с
`min_version=latest` — `document_version` равен текущей версии документа на
момент проверки (устаревшее прочтение не засчитывается); evidence записан
позже последнего «сброса» (см. §3, инвалидация).

`document_version` заполняется из `entity_versions.version_number`
(migration 0020) в момент записи evidence; доменные сущности кэшированного
поля версии НЕ имеют — проверка «latest» делает lookup последней версии
документа (`version_number DESC LIMIT 1`), а не читает поле сущности.

Уточнения реализации `latest` (задача 01a130e4): `doc_ref` сопоставляется с
`entity_versions` документа как голый id или с префиксом `doc_`; засчитывается
только ack с `target = doc_ref` и `doc_version`, равным текущей версии
(append/replace/rename/статус поднимают версию — нужен новый ack);
нетаргетированный ack версию конкретного документа не доказывает. Для
`doc_ref`, у которого нет версий (имя файла вроде `architecture.md`),
сохраняется прежнее совпадение без проверки версии. Причина отказа (с
требуемой версией) возвращается в `unblock[].reason` ошибки `rule_blocked`.

### 1.4 Completion note

При материализации `tasks[].acceptance_criteria` принимает список непустых строк.
Ядро сохраняет критерии в `acceptance_criteria_defined` той же новой задачи.
Повтор по `external_key` сохраняет входящий контекст в комментарии. На старых
задачах гейт также читает непустые критерии привязанных work units, кроме отменённых.
`plan.success_criteria` относятся ко всему плану. Claim фиксирует временного
исполнителя, `owner_assigned` — явное назначение на конкретную задачу.
Автор создания и автор evidence берутся из сессии, включая случай, когда
планом владеет другой человек.

`daruma_complete(result_summary=…)` передаёт `CompleteTask.note`. При
непустом результате ядро готовит task-scoped `completion_note` и проверяет
его в том же пакете событий, что и переход в done. Гейт проверяет все поля
из `required_fields` правила. После переоткрытия квитанция прошлого завершения остаётся в истории и повторный переход требует свежего результата либо отдельного допустимого evidence. Автор и время заполняются сервером, причина,
результат, статус критериев и ссылки на артефакты — из переданной заметки.
Блокирующее правило отклоняет весь пакет. Самоотчёт исполнителя не
удовлетворяет требованию независимой проверки тестов.

Для записи evidence требуется `project:write` вместе с правом основной
операции. Без него завершение работает по прежнему контракту и проверяет
уже записанное evidence. `SetStatus(done)` применяет существующие правила
и override. Прежние записи evidence доступны без миграции.

### 1.5 EnforcementResult и wire-контракт

```rust
enum Decision { Allowed, Warning, Blocked }

struct RuleCheckOutcome { rule_id, rule_key, decision, message, requirement }

struct EnforcementResult {           // агрегат по всем сработавшим правилам
    decision: Decision,              // max(blocked > warning > allowed)
    outcomes: Vec<RuleCheckOutcome>,
}
```

- `allowed` — мутация проходит, ответ без изменений.
- `warning` — мутация проходит; в ответе мутации (HTTP и MCP) добавляется
  `rule_warnings: [{rule_id, rule_key, message}]`. Это поле опциональное —
  существующие клиенты не ломаются.
- `blocked` — мутация НЕ выполняется; ошибка с кодом `rule_blocked`,
  телом `{rule_id, rule_key, requirement, outcomes[], unblock[]}`. Сообщение
  блокировки передаётся отдельно как `GateDecision::Blocked.message` и как
  префикс строковой ошибки, а не дублируется в `details`.
  Каждый элемент `unblock` содержит `rule_key`, `requirement_type`, потолок
  переиспользования evidence в `reach` и готовый к передаче в
  `daruma_evidence_submit` объект `evidence: {kind, target?, scope?}`.
  `scope` никогда не указывает на ещё не сохранённую сущность — ни на
  создаваемую триггером (`*.created`), ни на план, который создаёт тот же
  батч (новый план `MaterializePlan` на `task.created` его задач): вместо неё
  берётся ближайший сохранённый предок в пределах `reach`. Для требования,
  которое невозможно удовлетворить до создания сущности (в `reach` нет ни
  одного сохранённого элемента), `scope` отсутствует, а `note` объясняет
  необходимость override либо невозможность override для правила, которое
  его запрещает.
- Несколько сработавших правил: `outcomes[]` содержит ВСЕ результаты
  (blocked — первыми, затем warnings; внутри группы — по уровню scope от
  ближнего к дальнему, далее по `rule_key`). Для прохода нужно удовлетворить
  все blocked-правила; тело ошибки несёт полный список, чтобы агент/UI
  показали все требования сразу, а не по одному. `unblock[]` выровнен по
  blocked-префиксу `outcomes[]`: элемент с тем же индексом объясняет, как снять
  соответствующую блокировку.

Строковое сообщение ошибки заканчивается суффиксом
` | unblock: <compact JSON array>`. `rule_key` и операторские строки `target`
не запрещают этот разделитель. Парсер начинает с **последнего** вхождения,
пытается разобрать остаток как JSON-массив и при неудаче отступает к предыдущему
вхождению, повторяя попытку до успешного разбора. Это защищает и свободный
`message`, и JSON-суффикс от содержащего ` | unblock: ` операторского текста.
`unblock` остаётся отдельным массивом, а не
полем `outcomes`: `outcomes` уже содержит человеческий `message` той же ошибки
и `rule_id`; вложение потребовало бы либо дублировать `message` в каждой ошибке,
либо фильтровать и проецировать outcomes в handler.

**Override:** если `override_allowed=true`, мутация с `force=true` +
непустым `override_reason` проходит сквозь `blocked`. Поля доступны у
`SetStatus` и `SetPlanStatus` (MCP: `daruma_set_status` и
`daruma_plan_set_status`; для плана также HTTP `POST /v1/plans/{id}/status`).
Override едет на команде, а не на триггере: для обхода при завершении задачи
нужен `daruma_set_status status=done`, а не `daruma_complete`.
У `SetStatus` есть и опциональный `comment {body ≤ 4 KiB, kind}`: комментарий
записывается в одной транзакции с переходом и только если переход принят —
`blocked` от гейта, активный `blocks`-блокер или no-op переход комментарий не
создают (прецедент `completion_note` §1.4).
Обойдённый `blocked` возвращается исполнителю как warning, а в аудит попадает
как `RuleFired(overridden)` с `override_reason` (§1.6) — отдельно от
`RuleFired(warning)` рекомендаций того же перехода. Причину тримит ядро (гейт)
один раз, до проверки на пустоту, и персистит уже обрезанной — клиенты шлют её
как есть. Гейт сообщает обход хендлеру отдельным решением
`GateDecision::Overridden`. Для прохода required-правила `force` без
`override_reason` НЕ работает — молчаливый force пропускает только
can_start-предупреждение задачи, но не правило.

Уточнения: override применим только к `blocked` (warning не блокирует и
override не требует); если среди blocked есть хотя бы одно правило с
`override_allowed=false`, мутация отклоняется независимо от force;
can_start-семантика force остаётся отдельным, совместимым путём.

Остальные триггеры тоже могут блокировать мутацию, но их команды пока не несут
override-сигнал: `PlanCreated`, `ProjectCreated`, `TaskCreated`, `TaskHandoff`,
`RunBeforeExecute`, `RunBeforeComplete`, `DocumentCreated`. Им нужен тот же
escape-hatch, если продукт разрешает аварийный обход этих правил; это расширение
за рамками текущего изменения и потому оставлено явно видимым здесь.

### 1.6 RuleFired / Violation

Каждая проверка с решением warning/blocked/overridden пишет в event log:

```text
RuleFired { rule_id, rule_key, trigger_event, decision, actor, entity_ref, override_reason?, occurred_at }
```

`decision` ∈ `warning | blocked | overridden`. `overridden` — required-правило,
которое мутация прошла через `force` + `override_reason`; только у него
заполнен `override_reason` (обрезанная причина). Отдельного события
`RuleOverridden` нет: обход — это решение того же срабатывания, поэтому он едет
тем же `rule_fired` по каналу правил, и подписчики/вебхуки различают его по
`decision`. Поле `override_reason` опционально, поэтому ранее записанные
события читаются без изменений.

`allowed` НЕ логируется (шум). Violation — производное понятие (не отдельная
сущность): проекция `rule_firings` строится из этих событий; «проигнорированная
рекомендация» = RuleFired(warning), за которым мутация состоялась. Журнал
срабатываний и панель нарушений Cloud читают эту проекцию/события через
`events_since`/webhooks — отдельного cloud-хранилища нет (ADR).

### 1.7 Согласованная таксономия статусов (документы ↔ vision, artifact registry)

Две независимые шкалы — их НЕ смешиваем и не маппим друг на друга.

**Документы** (`DocumentStatus`, crates/domain/src/document.rs) — minimum
viable slice целевой vision-таксономии
(`draft/active/used/needs_review/accepted/outdated/replaced/archived`):

| v1 (6 статусов) | исходная таксономия (design) |
|---|---|
| `draft`, `active`, `outdated`, `archived` | совпадают 1:1 |
| `frozen` | добавлен вне исходного списка: терминальное состояние документа, чей anchor-task завершён (`Done`); отличен от `archived` (отменённый anchor / явная архивация) |
| `replaced` | зарезервирован («superseded by a newer document»); ядро пока не эмитит |
| — | `used`, `needs_review`, `accepted` осознанно отложены (расширение аддитивно: статус хранится TEXT) |

#### Инвариант живого якоря документа

`Draft` и `Active` — живые статусы (тот же набор, который выбирают
`list_live_by_task` и orphan sweep). `CreateDocument`, `SetDocumentStatus`
и `LinkDocumentToTask` проверяют их в общем guard ядра: `task_id` обязателен,
задача должна существовать и не быть `Done`/`Cancelled`. Проверка идёт до
идемпотентного no-op; legacy active orphan нельзя подтвердить повторным
`set_status active` или неизменённой ссылкой. REST и MCP направляют эти
мутации в тот же command handler; recommendation rules не ослабляют guard.

- Unlink живого документа и relink к terminal-задаче отклоняются без событий.
  Reanchor к существующей non-terminal задаче допустим. Совместимость проекта
  ссылки не ужесточается этим изменением: прежний core разрешал ссылку на
  задачу другого проекта или без проекта.
- `DeleteTask` отклоняется, если `list_live_by_task` не пуст, **до** изменения
  relations, plan membership и записи событий. Сначала явно архивируйте либо
  переякорьте документы; удаление после этого сохраняет settled evidence.
- Завершение задачи по-прежнему переводит её живые документы в `Frozen`,
  отмена — в `Archived`. `Frozen` остаётся читаемым settled artifact; новая
  активация требует живого якоря. Новый `Frozen` документ можно создать на
  существующей terminal-задаче, но не новый `Draft`/`Active`.
- Архивация и иные non-live переходы не требуют существования старого якоря:
  legacy orphan с `task_id = NULL` либо ghost id можно очистить обоими
  archive-командами. Архивный orphan можно привязать к живой задаче и затем
  активировать. Sweep остаётся backstop для legacy/direct projection edits,
  а не заменой command-time validation.

**Artifact registry** (`ArtifactStatus`, crates/domain/src/artifact.rs) —
отдельная шкала из 4 статусов (`pending/active/committed/deprecated`):
реестр версионирует ресурсы, а не
живые markdown-документы, поэтому унификации с `DocumentStatus` нет и не
планируется.

## 2. Наследование и переопределение

Уровни определения: `tenant → project → plan → task`; run наследует от task
(plan-run — от plan). **Маппинг Cloud:** workspace Cloud = tenant OSS
(migration 0024); self-hosted OSS — один tenant `self-hosted`, т.е.
tenant-правила там играют роль «правил инсталляции».

Уровень `plan` — это цепочка предков плана от корня к самому плану
(`parent_plan_id`): правило родительского плана действует в дочерних.
Задача в нескольких планах получает отдельную цепочку на каждое членство
(`tenant → project → предки плана → план → task`): наследование, ослабление
и evidence разрешаются внутри своей ветки, соседние планы не переопределяют
и не удовлетворяют правила друг друга; правило, effective в нескольких
ветках, срабатывает один раз и блокирует, если не выполнено хотя бы в одной.
Без членства цепочка — `tenant → project → task`. Родитель без строки
плана (legacy-«призрак») заканчивает обход: он остаётся в цепочке как scope,
неизвестны только его предки, ошибки нет. Цикл предков — отказ
(`cyclic plan scope ancestry`) до записи.

Effective rules для сущности E:

1. Собрать правила всех уровней цепочки E (tenant, project, plan, task).
2. Сгруппировать по `rule_key`; правило нижнего уровня **переопределяет**
   правило того же `rule_key` верхнего уровня.
3. Политика ослабления: переопределение, понижающее строгость
   (`required → recommendation/off`), допустимо только если у
   переопределяемого (родительского) правила `override_allowed = true`.
   Усиление (`off → recommendation → required`) допустимо всегда.
4. `enabled=false` у родителя = правило не участвует (но `rule_key` нижнего
   уровня может ввести своё).

Конфликт одного `rule_key` на одном уровне запрещён (уникальный индекс
`(scope, rule_key)`).

Граничные случаи:
- `enabled=false` у родителя не мешает дочернему уровню ввести собственное
  правило с тем же `rule_key` (это усиление — разрешено всегда);
- выключение унаследованного правила дочерним уровнем — это ослабление до
  `off` и подчиняется той же политике: требует `override_allowed=true` у
  родительского правила;
- политика ослабления применяется к `mode` и `enabled` одинаково.

## 3. Инварианты

1. **Никаких действий у правил.** Выход проверки — только
   EnforcementResult + RuleFired + проекция. (анти-Zapier)
2. **off не вычисляется**; правило `enabled=false` не загружается в проверку.
3. **Zero-cost без правил:** effective-rules per scope кэшируются; при пустом
   наборе гейт — один lookup в кэш, ноль SQL на горячем пути. Инвалидация
   синхронна с persist Rule*-события: сбрасывается кэш scope правила и всех
   дочерних scope. Гонки исключены архитектурно: workspace обслуживается
   единственным in-process AppState (WorkspaceRouter держит один handle на
   workspace), распределённых копий кэша нет.
4. **Evidence иммутабелен:** правка запрещена, supersede разрешён; satisfaction
   учитывает только не-superseded записи.
5. **Каждый warn/block/override оставляет след** (RuleFired с `decision`) с
   actor из EventEnvelope.
6. **Мутации правил и evidence — только event-sourced** через Command
   (RuleCreated/RuleUpdated/RuleDisabled/RuleDeleted, EvidenceRecorded,
   EvidenceSuperseded);
   прямой SQL запрещён (ADR).
7. **Гейт стоит до persist** и покрывает ВСЕ пути перехода (SetStatus,
   CompleteTask, drain) через общую точку — нельзя «обойти» правило другим
   эндпойнтом. Нюанс drain: `AcquireClaim` диспатчится ДО `SetStatus`,
   а claim сам по себе не гейтится (claim — не
   переход состояния). Требование к реализации: при
   blocked-переходе drain обязан компенсировать — освободить claim
   (`ReleaseClaim`), иначе задача останется заклеймленной без работы.
8. **Детерминизм:** проверка не делает сетевых вызовов и не зависит от
   времени, кроме сравнения версий/наличия evidence.

## 4. Хранение и API (эскиз, детали — в задачах реализации)

- Таблицы (per-workspace OSS SQLite, миграции `crates/storage/migrations/`):
  `lifecycle_rules` (колоночная, по образцу artifact registry; уникальный
  индекс `(scope_kind, scope_id, rule_key)`), `evidence`,
  `rule_firings` (проекция RuleFired).
- События: `RuleCreated/RuleUpdated/RuleDisabled/RuleDeleted`, `EvidenceRecorded/
  EvidenceSuperseded`, `RuleFired` — в общий event log.
- HTTP: `GET/POST/PATCH /v1/rules` и `DELETE /v1/rules/{id}` (безвозвратное
  удаление из активной проекции с сохранением event log; tenant-scope),
  `GET/POST/PATCH /v1/projects/{id}/rules` (+ plan/task scope через query
  или вложенные пути) — по образцу project_settings (Command-based).
- MCP: чтение effective rules + запись evidence — в default-профиль
  (агенту нужно видеть, что от него требуют, и оставлять след);
  CRUD правил — full/admin.
- RBAC мутаций правил — на стороне Cloud (`require_rules_manage()`).
- Cloud НЕ хранит копию правил в своей БД: кабинет читает и пишет их напрямую
  в workspace через `/v1` (ADR) — задачи «синхронизации Cloud↔OSS» не
  существует by design; self-hosted OSS управляет правилами тем же API.

## 5. Примеры (формат v1)

```json
{
  "rule_key": "read-architecture-md",
  "title": "Перед утверждением плана прочитать architecture.md",
  "scope": {"project": "example-project"},
  "trigger": "plan.before_approve",
  "requirement": {"type": "read_artifact",
                  "doc_ref": "architecture.md", "min_version": "latest"},
  "mode": "required", "override_allowed": false,
  "message": "Перед утверждением плана подтвердите чтение актуальной версии architecture.md."
}
```

```json
{
  "rule_key": "auth-impact-check",
  "title": "Проверка влияния задачи на модуль авторизации",
  "scope": {"project": "example-project"},
  "trigger": "task.before_start",
  "condition": {"changed_paths": ["crates/auth/**", "**/users/**", "**/permissions/**"]},
  "requirement": {"type": "impact_check", "target": "auth-module",
    "required_fields": ["affected_components","risk_level","migration_needed","tests_needed","reasoning"]},
  "mode": "required", "override_allowed": true,
  "message": "Перед стартом задачи нужно проверить влияние изменений на авторизацию, пользователей и права доступа."
}
```

```json
{
  "rule_key": "completion-note",
  "title": "Запрет завершения задачи без who/when/why",
  "scope": {"tenant": true},
  "trigger": "task.before_complete",
  "requirement": {"type": "completion_note",
    "required_fields": ["actor","completed_at","reason","result_summary",
                        "acceptance_criteria_status","related_artifacts"]},
  "mode": "required", "override_allowed": true,
  "message": "Задачу нельзя завершить без отметки: кто, когда, зачем, что сделано и почему результат принят."
}
```

Примечания к примерам:
- пример 2: условие `affected_modules: [auth, users, permissions]` в v1
  выражается через `changed_paths` — носителя «модулей» в ядре нет
  (см. reserved-политику §1.2);
- нормализация имён: requirement.type = `read_artifact`, а
  `document_read_ack` — kind его evidence (таблица соответствия §1.3).

## 6. Покрытие исходных design-правил

| design-правило | механизм v1 |
|---|---|
| 1 цель задачи | Cloud-валидация (UI/шаблон): непустая цель в description; отдельного requirement-типа в ядре v1 НЕТ (кандидат v2: `description_required`) |
| 2 критерии завершения | `acceptance_criteria_required` на `task.before_start`/`before_complete` |
| 3 контекст задачи | Cloud-шаблон: `task.before_start` + `read_artifact`/`impact_check` |
| 4–5 исполнитель и причина действия | EventEnvelope.actor (есть всегда) + Evidence.reason |
| 6 документ привязан к задаче | OSS doc↔task binding + `document_linked` на `task.before_complete` |
| 7–8 триггер и потребитель документа | носитель — метаданные документа; проверка — Cloud-шаблон (Cloud-only в v1, ядро поля не валидирует) |
| 9 ЖЦ артефакта | статусы документов/артефактов (registry, migration 0036) |
| 10–11 завершение с результатом и who/when/why | `completion_note` (пример 3) |
| 12 решения фиксируются | Evidence kind=`decision_record` (+ reserved `decision.created`) |
| 13 допущения явные | Cloud-шаблоны задают `required_fields` с полем `assumptions` для `decision_record`/`impact_check`; ядро конкретный состав полей не фиксирует |
| 14 блокер имеет владельца | `owner_required` + существующий Relation::Blocks |
| 15 формализованная передача | Cloud-шаблон handoff на `task.before_start` после смены исполнителя; синергия с Handoff contracts — на общем гейте |

## 7. Открытые вопросы (не блокируют v1)

- `plan.before_start` как отдельная точка — нужна ли двухфазность
  draft→approved→active у планов (продуктовое решение Cloud).
- Decision как полноценная сущность ядра (сейчас — Evidence).
- `task_labels`/`affected_modules` в Condition — ждут носителя в ядре.
- Command-поверхность артефактов (WorkUnit-слой) — её
  появление активирует триггеры `artifact.*`.

## Независимое подтверждение тестов (2026-09-11)

Опциональное требование `independent_test_verification` содержит
`executor_id` (аутентифицированный principal исполнителя) и `source_revision`
(полный Git SHA из 40 или 64 hex-символов). Применяйте его к
`task.before_complete`, режим `required`, `override_allowed=false`.
Владелец приёмки фиксирует исполнителя и ревизию в правиле; gate не выводит
авторство кода из того, кто нажал «завершить», имени агента или git author.
При изменении проверяемого кода обновите закреплённую ревизию.

Подтверждение — `artifact_created` на **той же task scope**, с точным
`target: "test-verification:<source_revision>"` и `payload: {"passed": true}`. С миграции 0070 gate требует также
серверный уровень `locally_attested` или `server_verified` из подписанной
квитанции `POST /v1/evidence/attest`. На хостинге challenge привязан к агенту токена и к идентификатору исполнителя из `HostPrincipal`. При проверке независимости используется этот идентификатор.
Проектное/tenant evidence, пустой target, другая ревизия, строка `"true"`,
отозванное свидетельство и самоаттестация не удовлетворяют требование.

`authenticated_actor_id` ставится сервером из identity аутентифицированного
запроса на `/v1/evidence` и `/v1/commands`; `NewEvidence` этого поля не принимает.
Оно должно совпасть с записанным `actor.id` и отличаться от `executor_id`.
Поля `actor_id`/`attested_by_verifier` внутри payload не являются доказательством.
Для этого gate нужна отдельная аутентифицированная identity verifier; другой
chat под тем же principal не считается независимым. Старое/offline evidence
остаётся читаемым, но без серверной отметки не проходит это требование.
Миграция 0055 добавляет nullable-колонку без фиктивного backfill.

Это проверка атрибуции и привязки свидетельства. Она не запускает тесты и не
доказывает, что два principal принадлежат разным людям. Управление правилами
остаётся у существующего авторизованного владельца политики.
