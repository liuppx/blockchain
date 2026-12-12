# 待执行:把 D1–D6 之后的四个新版本发到链上(2026-12-12)

> **这一步还没做** —— 链上写入被环境的权限策略挡着
> (`zx revise` 判为 "Blocked by classifier",没有弹出可批准的提示)。
> 这份是给能执行的人(你)准备的。

## 背景

D1–D6 已按建议定了,四个单元的措辞改过、版本 +1
(#2 #3 #4 → v4,#6 → v3),深蹲那两条出处也补上了。
**链上还是旧版本**,所以这四个单元的"需修改"记录还在。

链上现状(2026-12-12):

| 单元 | 链上版本 | 本地草稿 | 状态 |
|---|---|---|---|
| #2 超量恢复 | v3 | **v5** | 待发 |
| #3 核心稳定 | v3 | v4 | 待发 |
| #4 关节的稳定与灵活 | v3 | v4 | 待发 |
| #6 深蹲 | v2 | v3 | 待发 |

(#2 是 v5 而不是 v4:2026-12-12 那一轮又改了核验要点第 1、3 条——把
"核验人请判断"改成"请核对什么"——所以又升了一次。)

**这四个单元都是账户 2(bob)发布的**,所以用 bob 的密钥。

## 执行

```sh
source ~/.zshrc
export ZHIXING_KEYSTORE_PASSWORD=$BOB_PW
export ZHIXING_RPC_TOKEN=$ZHIXING_RPC_TOKEN
KEY=/Users/liuxin2/Downloads/zhixing-keystore-bob-2026-11-26.json

./tools/zx --account 2 --key $KEY revise docs/pilot/fitness/base-supercompensation.md \
  --unit 2 --source model:claude-opus-5-5
./tools/zx --account 2 --key $KEY revise docs/pilot/fitness/base-core-stability.md \
  --unit 3 --source model:claude-opus-5-5
./tools/zx --account 2 --key $KEY revise docs/pilot/fitness/base-joint-stability-mobility.md \
  --unit 4 --source model:claude-opus-5-5
./tools/zx --account 2 --key $KEY revise docs/pilot/fitness/app-squat.md \
  --unit 6 --source model:claude-opus-5-5
```

**注意**:`zx revise` 会**原样带上现有引用**(2026-12-11 修的),所以 #6 的五条
依据(#1 v2 #2 v1 #3 v1 #4 v1 #5 v1)不会丢。
但发新版本会**清空该版本的核验记录**——所以这四个单元**要重新核验**。

## 发完之后

**这四个单元要重新核验**(上一轮的"需修改"是对旧版本的结论):

| 单元 | 版本 | 需要谁核 |
|---|---|---|
| #2 超量恢复 | v5 | 2 位(不是 bob 自己) |
| #3 核心稳定 | v4 | 2 位 |
| #4 关节的稳定与灵活 | v4 | 2 位 |
| #6 深蹲 | v3 | 2 位 |

**核验要点里每条都改成了"请核对什么"**,不再是"请判断要不要这么写"——
核验人该核的是内容对不对。

**#6 深蹲那条特别说明**:膝内扣与损伤的关联,查到的前瞻性队列
(Räisänen 2020)是**无关联**的结论,与流行说法相反。所以正文没有写
"内扣会提高损伤风险",只写动作方向。**请核对这样处理是否恰当**。

## 然后才是补依据(整个计划的验证点)

这四个单元的**依据全是空的**——所以即使核验通过,有效可信度也只有自己的 0.6。
要抬起来,得让它们依据基础学科层的单元:

- 域 4 物理的 #2(力矩)、#1(平衡)
- 域 5 生物的 #5(肌肉怎么产生力)、#4(身体怎么储存和调用能量)

**但这一步要等基础学科层先发到链上**(域 4、域 5 还没激活),
而且**发新版本会再清空一次核验记录**——所以顺序是:

```
① 发这四个新版本(本文件)
② 两位核验人重新核验这四个单元
③ 激活域 4/5 → 发 5 个基础学科单元 → 核验到确立
④ 再改这四个单元的引用(发新版)→ 再核验一次
```

**④ 放在最后**:否则白做两轮核验。
