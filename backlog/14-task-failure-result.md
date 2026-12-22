# 14 · Типизировать результат обработки отказа задачи

[P2 · Бэклог](README.md) · PHP · Репозиторий задач и HTTP API

## Текущее поведение

[TaskStatus](../packages/core/src/Domain/Enums/TaskStatus.php) уже содержит пять состояний. [TaskRepository::markFailed](../packages/core/src/Infrastructure/Repositories/TaskRepository.php) возвращает массив с полем `outcome` и необязательными `status`, `attempts`. [TaskController](../packages/core/src/Laravel/Http/Controllers/TaskController.php) разбирает исход строками и при отсутствии полей подставляет `null`. Метод входит в публичный класс пакета.

## Работа

1. Зафиксировать текущие переходы и ответы на пяти примерах. Проверить потребителей результата в контроллере, репозитории и пакетных тестах. Согласовать способ перехода для внешних клиентов публичного PHP API.
2. Ввести перечисление исходов и типизированный результат. Для `requeued` обязательны `TaskStatus::Pending` и число попыток, для `failed` — `TaskStatus::Failed` и число попыток. Для отказов в доступе или владении состояние чужой задачи не выдавать.
3. Перевести внутренние вызовы на исчерпывающий разбор исхода. Сохранить [правила повторов](13-worker-failure-codes.md), проверку номера аренды, вызовы наблюдателя и очистку multipart после фиксации транзакции.
4. Оставить прежний HTTP-формат. Если совместимый релиз требует старой сигнатуры PHP, сохранить преобразование к массиву на публичной границе и описать миграцию. Проверить снимок публичного API.

## Приёмка

| Исход | Видимый результат |
|---|---|
| `requeued` | HTTP 200, статус `pending`, корректное число попыток |
| `failed` | HTTP 200, статус `failed`, корректное число попыток |
| `not_found` | HTTP 404 без данных о состоянии |
| `forbidden` | HTTP 403 без раскрытия владельца и изменения задачи |
| `lease_superseded` | HTTP 409, новая попытка не затронута |

- [x] Нельзя создать результат успешного перехода с пустыми полями или чужим статусом.
- [x] [Интеграционные тесты](../packages/core/tests/Pg/PgIntegrationTest.php) и [проверки надёжности](../packages/core/tests/Pg/PgReliabilityTest.php) покрывают последнюю попытку, повтор и запоздалый отчёт. Нет двойного уведомления и повторной очистки.

## Совместимость и сравнение HTTP-ответов

- Введён публичный метод `TaskRepository::recordFailure(...): TaskFailureResult` с перечислением `TaskFailureOutcome`.
- Сигнатура `TaskRepository::markFailed(...): array` сохранена для совместимости с v1.x и делегирует в `recordFailure(...)->toArray()`. Для миграции внешних клиентов рекомендуется переход на `recordFailure()`.
- Все пять HTTP-ответов `/api/browsehub/v1/tasks/{task}/fail` совпадают с поведением до изменения:
  - `requeued`: HTTP 200 `{"task_id":"<uuid>","status":"pending","attempts":1}`
  - `failed`: HTTP 200 `{"task_id":"<uuid>","status":"failed","attempts":2}`
  - `not_found`: HTTP 404 `{"error":"Task not found."}`
  - `forbidden`: HTTP 403 `{"error":"Task belongs to another workstation or profile."}`
  - `lease_superseded`: HTTP 409 `{"error":"Task lease superseded or inactive.","code":"lease_superseded"}`

## Проверка

Выполнить `make php-test`, `make php-test-pg`, `make analyse` и `make php-api`. Приложить сравнение HTTP-ответов до и после для всех пяти строк.
