# 结构化输出约束形式，不替你核实含义

| 字段 | 内容 |
|---|---|
| 层级 | 基础 |
| 主题 | 模型原理 |
| 来源 | 模型生成(GPT-6.2-Astra) |
| 状态 | **待核验** |
| 版本 | v1 |
| 语言 | zh |

## 核心陈述

受约束解码可以让模型输出符合指定的格式或结构规则，例如 JSON Schema 中声明的字段和类型。结构有效只说明结果满足这些形式规则，不能单独证明其中的事实正确、证据充分或符合应用业务规则。

## 正文

### 格式约束解决什么问题

普通文本生成时，应用可能收到无法解析的 JSON、缺字段的对象或意料之外的枚举值。结构化输出方法会在生成时施加约束，让完成且非拒答的输出符合指定 schema 的一部分或全部约束。具体能支持哪些 schema 规则、如何处理拒答和未完成响应，取决于所用实现。

JSON Schema 可以声明对象属性、类型、必需字段和枚举等约束。满足这些规则的对象仍可能包含错误事实。例如，字段 `天气` 的类型是字符串，值写成“晴天”，只能说明类型符合要求，不能说明当天真的晴朗。结构约束也不能自动知道两个字段之间的业务关系，例如结束时间晚于开始时间。

因此应区分三件事：

1. **语法与结构**：输出能否解析，是否符合 schema。
2. **业务约束**：字段之间及字段与应用状态之间的规则是否成立。
3. **内容依据**：值是否被输入资料、可信数据源或其他证据支持。

这些检查可能需要不同机制。JSON 解析和 schema 校验检查前两类中的形式部分，程序代码可检查可表达的业务规则，证据核对或专门评测用于判断内容依据。不能把第一类检查的成功当成后两类都成功。

### 限制与实现差异

受约束解码的研究会分别评估约束遵循、schema 覆盖范围、生成质量和效率，说明“符合约束”本身不是完整的应用质量指标。不同 API、模型和解码库支持的 schema 子集可能不同，应用需要检查所用实现的文档与错误响应。

## 自己验证

下面只使用 Python 标准库，演示语法、简单类型和业务规则是不同检查。代码并不实现完整 JSON Schema 校验器。

```python
import json


def validate_event(raw):
    value = json.loads(raw)
    if not isinstance(value, dict):
        raise ValueError("根值必须是对象")
    if set(value) != {"start", "end", "summary"}:
        raise ValueError("字段集合不符合约定")
    if not all(isinstance(value[key], int) for key in ("start", "end")):
        raise ValueError("时间字段必须是整数")
    if not isinstance(value["summary"], str):
        raise ValueError("summary 必须是字符串")
    if value["end"] <= value["start"]:
        raise ValueError("结束时间必须晚于开始时间")
    return value


assert validate_event('{"start": 10, "end": 12, "summary": "会议"}')
try:
    validate_event('{"start": 10, "end": 9, "summary": "会议"}')
except ValueError as error:
    print(error)
```

预期打印“结束时间必须晚于开始时间”。第二个对象是合法 JSON，字段类型也符合约定，但违反了业务规则。把 `summary` 改成没有事实依据的描述，以上检查仍会接受它，这说明内容真实性需要另行验证。

## 适用范围与局限

- 适用：需要稳定机器可读格式、希望减少解析和字段形状错误的模型应用。
- 不适用 / 会失效的情况：把 schema 校验当作事实核验、权限检查或安全策略的替代品。
- 容易过时的部分：特定 API、模型和解码库支持的 schema 范围及拒答表示方式。

## 引用

| 单元 | 类型 | 引用时的版本 | 为什么引用 |
|---|---|---|---|
| [预测下一个词元](base-next-token-prediction.md) | 参见 | v2 | 生成过程与解码约束相关，但本单元聚焦输出校验边界。 |

## 证据

| 论断 | 出处 | 证据类型 |
|---|---|---|
| 受约束解码用于生成满足 JSON Schema 约束的输出，相关评估会分别考察约束符合度、schema 覆盖、输出质量和效率 | Tam et al. (2025), *JSONSchemaBench: A Rigorous Benchmark of Structured Outputs for Language Models*, arXiv:2501.10868v3, https://arxiv.org/abs/2501.10868v3 | 论文 |
| Structured Outputs 对完成且非拒答的输出施加 schema 约束，应用还需处理拒答、不完整响应、API 错误及 schema 未表达的业务规则 | OpenAI, *Structured model outputs*, 查阅于 2026-12-11, https://developers.openai.com/api/docs/guides/structured-outputs | 官方文档 |
| 示例中的类型与跨字段规则由标准库代码分别检查 | 本文代码 | 可重复实验 |

## 核验要点(给人类审查者)

1. JSONSchemaBench 的著录信息及文中对评估维度的概括是否与论文一致。
2. 论文对多个系统和 schema 的结果是否支持正文有限度的表述，避免把特定实现的保证说成所有系统的保证。
3. 运行示例，确认标准库代码只声称检查了它实际覆盖的字段、类型与时间顺序规则。
4. 官方文档可能更新，核验时重新确认完成、拒答和不完整响应的定义及适用 API。

## 核验记录

| 核验人 | 版本 | 结论 | 日期 | 说明 |
|---|---|---|---|---|
