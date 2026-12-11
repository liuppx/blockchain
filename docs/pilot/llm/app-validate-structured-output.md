# 结构化输出返回后，按三层边界校验

| 字段 | 内容 |
|---|---|
| 层级 | 应用 |
| 主题 | 工程与成本 |
| 来源 | 模型生成(GPT-6.2-Astra) |
| 状态 | **待核验** |
| 版本 | v1 |
| 语言 | zh |

## 核心陈述

接收模型的结构化输出时，依次处理响应状态、数据结构和业务规则，再根据风险检查内容依据。结构或业务校验失败时，不要把该结果当成有效业务对象继续执行。

## 正文

### 怎么做

以下示例使用 Python 3.12.13 标准库，验证一个“创建日程”对象。它检查完整性、字段类型、时间顺序和用户可选的日历 ID。它不调用模型，也不判断摘要是否真实。

```python
import json


ALLOWED_CALENDARS = {"work", "personal"}


def parse_event(raw):
    value = json.loads(raw)
    if not isinstance(value, dict):
        raise ValueError("response must be a JSON object")

    required = {"calendar_id", "start_minute", "end_minute", "summary"}
    if set(value) != required:
        raise ValueError("unexpected or missing fields")
    if value["calendar_id"] not in ALLOWED_CALENDARS:
        raise ValueError("unknown calendar")
    if type(value["start_minute"]) is not int or type(value["end_minute"]) is not int:
        raise ValueError("minutes must be integers")
    if not 0 <= value["start_minute"] < value["end_minute"] <= 1440:
        raise ValueError("invalid time range")
    if not isinstance(value["summary"], str) or not value["summary"].strip():
        raise ValueError("summary must be non-empty text")
    return value


good = '{"calendar_id":"work","start_minute":600,"end_minute":660,"summary":"Planning"}'
print(parse_event(good)["calendar_id"])

bad = '{"calendar_id":"admin","start_minute":600,"end_minute":660,"summary":"Planning"}'
try:
    parse_event(bad)
except ValueError as error:
    print(error)
```

预期输出 `work` 和 `unknown calendar`。生产系统还应处理非成功响应、拒答、截断或缺少输出等状态，具体字段依所用 API 而定。通过校验后，如果日程摘要影响外部操作，仍要按产品风险检查来源，必要时让用户确认。

### 为什么

- 检查响应状态，是因为模型 API 可返回拒答、错误或未完成响应，不能假设总有可用对象。
- 检查字段和类型，是因为下游程序依赖稳定的数据形状。
- 检查日历权限及时间范围，是因为 JSON Schema 形状无法代替应用当前状态和业务约束。
- 检查内容依据或请求用户确认，是因为类型正确、规则合法的文本仍可能不符合用户真实意图。

### 常见错误

| 错误 | 为什么会出错 | 怎么纠正 |
|---|---|---|
| 只检查响应是否为合法 JSON | 合法 JSON 可以缺字段、类型错误或违反业务规则 | 依次做 schema 与业务约束校验 |
| 结构化输出成功就直接执行副作用 | 字段值仍可能越权、过期或无事实依据 | 再检查权限、实时状态和必要的用户确认 |
| 校验失败后自动把原文送回模型重试直到成功 | 可能掩盖持续的格式或语义问题，增加成本且没有上限 | 限制重试次数并记录失败类别，无法修复时走安全的人工或错误路径 |

## 自己验证

运行上述代码，确认合法示例被接受，未知日历被拒绝。再分别将 `end_minute` 改为字符串、将结束时间改早、移除 `summary`，观察程序在执行任何日程动作前都拒绝输入。最后把摘要改成与用户原话不符但非空的文字，程序仍会接受它，说明本例的校验边界不包含事实核验。

## 适用范围与局限

- 适用：模型输出将被应用解析、保存或用于后续操作的流程。
- 不适用 / 会失效的情况：把本地字段校验当作授权、并发一致性或事实核验机制；副作用前仍需使用系统真实状态再次确认。
- 容易过时的部分：具体模型 API 的拒答、截断和结构化输出响应格式。

## 引用

| 单元 | 类型 | 引用时的版本 | 为什么引用 |
|---|---|---|---|
| [结构化输出约束形式，不替你核实含义](base-constrained-output.md) | 依据 | v1 | 说明结构约束和内容正确性是不同问题。 |
| [工具调用:模型提出请求,应用执行工具](base-tool-calling.md) | 参见 | v2 | 输出经过应用代码检查后可能进入工具或业务操作。 |

## 证据

| 论断 | 出处 | 证据类型 |
|---|---|---|
| 特定结构化输出实现要求应用处理拒答、不完整响应、API 错误和未由 schema 表达的业务规则 | OpenAI, *Structured model outputs*, 查阅于 2026-12-11, https://developers.openai.com/api/docs/guides/structured-outputs | 官方文档 |
| 示例中的字段、类型、范围与枚举校验结果 | Python 3.12.13 标准库 `json` 与可运行代码 | 可重复实验 |

## 核验要点(给人类审查者)

1. 实跑示例，检查错误路径是否都在产生副作用前拒绝输入。
2. 核对 `type(value) is int` 是为排除 Python 中 `bool` 是 `int` 子类这一具体实现细节，并评估是否应改为其他语言无关表达。
3. 若改成真实 API 示例，注明接口、模型和查阅日期，并覆盖拒答及未完成响应。
4. 检查“必要时让用户确认”的产品判断边界，不要把它误写成所有场景统一要求。

## 核验记录

| 核验人 | 版本 | 结论 | 日期 | 说明 |
|---|---|---|---|---|
