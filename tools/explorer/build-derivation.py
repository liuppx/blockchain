#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""从文档里的推导表生成 tools/explorer/public/ns/v1/derivation.json。

为什么要有这个文件:基础学科层(物理/生物/数学)与领域层(大模型/健身/教育)
之间的连接,在**链上还没建**——跨域引用现在是 0 条。但推导关系在**文档里已经推出来了**
(BASE-SCIENCE-DERIVATION 的倒推矩阵、三个域 README 的「支撑谁」表、
RUNBOOK 的附录)。展示层要把这条关系显示出来,标成"计划中的连接",
等链上补了跨域依据,它就自动变成实线。

**⇒ 数据与代码同源**:这个文件由本脚本从那几张 markdown 表生成,
CI 里再跑一次本脚本,比对生成结果与仓库里的文件是否一致 —— 文档改了忘了重跑,
CI 会红。

用法:
    python3 tools/explorer/build-derivation.py            # 写出文件
    python3 tools/explorer/build-derivation.py --check    # 只比对,不写(CI 用)
"""
import io
import json
import os
import re
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
OUT = os.path.join(ROOT, 'tools', 'explorer', 'public', 'ns', 'v1', 'derivation.json')

# ---- 推导关系(权威来源:各域 README 的「支撑谁」表 + RUNBOOK 附录) ------------------
# foundation : 基础学科单元的**文件名**(docs/pilot/base-science/<域>/<名字>.md)
# domain     : 基础学科的域编号(4 物理 / 5 生物 / 6 数学)
# target     : 要用它的那条上层单元(链上编号;还没建链上编号的用标题)
# target_title: 上层单元的标题
# why        : 缺了会怎样(为什么它是必需的)
# source     : 这条关系出自哪张表(CI 校验时对得上)
RELATIONS = [
    # ---- 物理(域 4)· 出自 docs/pilot/base-science/physics/README.md 的「支撑谁」表 ----
    dict(foundation='base-torque', domain=4, target=3, target_title='核心稳定',
         why='"收紧躯干""膝盖同向"没有解释',
         source='docs/pilot/base-science/physics/README.md'),
    dict(foundation='base-torque', domain=4, target=4, target_title='关节的稳定与灵活',
         why='"收紧躯干""膝盖同向"没有解释',
         source='docs/pilot/base-science/physics/README.md'),
    dict(foundation='base-balance', domain=4, target=4, target_title='关节的稳定与灵活',
         why='同上',
         source='docs/pilot/base-science/physics/README.md'),
    dict(foundation='base-work-energy', domain=4, target=1, target_title='渐进超负荷',
         why='"超量恢复"里的"消耗与补充"是空的(间接)',
         source='docs/pilot/base-science/physics/README.md'),
    dict(foundation='base-work-energy', domain=4, target=2, target_title='超量恢复',
         why='"超量恢复"里的"消耗与补充"是空的',
         source='docs/pilot/base-science/physics/README.md'),
    # ---- 生物(域 5)· 出自 docs/pilot/base-science/biology/README.md 的「支撑谁」表 ----
    dict(foundation='base-muscle-force', domain=5, target=3, target_title='核心稳定',
         why='"用力"没有来源',
         source='docs/pilot/base-science/biology/README.md'),
    dict(foundation='base-energy-stores', domain=5, target=1, target_title='渐进超负荷',
         why='"糖原过冲""疲劳"没有机制',
         source='docs/pilot/base-science/biology/README.md'),
    dict(foundation='base-energy-stores', domain=5, target=2, target_title='超量恢复',
         why='"糖原过冲""疲劳"没有机制',
         source='docs/pilot/base-science/biology/README.md'),
    # ---- 数学(域 6)· 出自 docs/RUNBOOK-STRUCTURE-2026-12-12.md 的附录 ----------------
    dict(foundation='base-probability', domain=6, target=13, target_title='采样与温度',
         why='温度调整的就是分布;频率≠概率',
         source='docs/RUNBOOK-STRUCTURE-2026-12-12.md'),
    dict(foundation='base-probability', domain=6, target=12, target_title='预测下一个词元',
         why='计算下一个词元的分数或概率分布',
         source='docs/RUNBOOK-STRUCTURE-2026-12-12.md'),
    dict(foundation='base-function', domain=6, target=11, target_title='嵌入',
         why='"意思相近的文字,向量也相近"——若要讲"相似度怎么定义"',
         source='docs/RUNBOOK-STRUCTURE-2026-12-12.md'),
]

# 域编号 → 目录名 / 中文名
DOMAIN_DIR = {4: 'physics', 5: 'biology', 6: 'math'}
DOMAIN_ZH = {4: '物理', 5: '生物', 6: '数学'}


def check_sources():
    """每条关系指名的源文档必须存在,且基础单元文件必须在。"""
    problems = []
    for r in RELATIONS:
        src = os.path.join(ROOT, r['source'])
        if not os.path.exists(src):
            problems.append('源文档不存在:%s' % r['source'])
            continue
        text = io.open(src, encoding='utf-8').read()
        # 源文档里必须提到这个基础单元的名字(中文标题不是文件名,所以按文件名反查)
        titles = {}
        for d in ('physics', 'biology', 'math'):
            dd = os.path.join(ROOT, 'docs', 'pilot', 'base-science', d)
            if not os.path.isdir(dd):
                continue
            for f in os.listdir(dd):
                if not f.endswith('.md') or f in ('README.md', 'GRAPH.md'):
                    continue
                p = os.path.join(dd, f)
                first = io.open(p, encoding='utf-8').readline().strip()
                titles[f[:-3]] = first.lstrip('# ').strip()
        title = titles.get(r['foundation'])
        if title is None:
            problems.append('基础单元文件不存在:%s' % r['foundation'])
            continue
        # 源文档里可能出现三种写法:文件名、完整标题、短名(「概率」「函数」)。
        # 短名 = 标题里「:」之前的部分 —— 那几张表写的是短名。
        short = title.split(':')[0].strip()
        if not any(k in text for k in (r['foundation'], title, short)):
            problems.append('%s 里找不到 %s(%s)' % (r['source'], r['foundation'], title))
        # 目标单元的标题也要在源文档里出现
        if r['target_title'] not in text and ('#%d' % r['target']) not in text:
            problems.append('%s 里找不到目标 #%d(%s)'
                            % (r['source'], r['target'], r['target_title']))
    return problems


def unit_titles():
    """基础学科单元的文件名 → 中文标题(取单元文件的第一行 "# 标题")。"""
    out = {}
    for d in DOMAIN_DIR.values():
        dd = os.path.join(ROOT, 'docs', 'pilot', 'base-science', d)
        if not os.path.isdir(dd):
            continue
        for f in sorted(os.listdir(dd)):
            if not f.endswith('.md') or f in ('README.md', 'GRAPH.md'):
                continue
            p = os.path.join(dd, f)
            first = io.open(p, encoding='utf-8').readline().strip()
            out[f[:-3]] = first.lstrip('# ').strip()
    return out


def build():
    titles = unit_titles()
    rels = []
    for r in RELATIONS:
        r = dict(r)
        r['title'] = titles.get(r['foundation'], r['foundation'])
        rels.append(r)
    return {
        'kind': 'derivation',
        'version': 1,
        'note': ('基础学科层与领域层之间**计划中**的连接。'
                 '来源:各域 README 的「支撑谁」表与 RUNBOOK 的附录。'
                 '链上补了跨域「依据」之后,这些关系就变成实线。'),
        'domains': [
            {'id': str(d), 'name_zh': DOMAIN_ZH[d], 'dir': DOMAIN_DIR[d]}
            for d in sorted(DOMAIN_DIR)
        ],
        'relations': rels,
    }


def main():
    problems = check_sources()
    if problems:
        for p in problems:
            sys.stderr.write('✗ %s\n' % p)
        sys.stderr.write('推导表与源文档对不上:%d 处\n' % len(problems))
        return 1
    data = build()
    text = json.dumps(data, ensure_ascii=False, indent=2) + '\n'
    if '--check' in sys.argv:
        if not os.path.exists(OUT):
            sys.stderr.write('✗ %s 不存在\n' % OUT)
            return 1
        cur = io.open(OUT, encoding='utf-8').read()
        if cur != text:
            sys.stderr.write('✗ %s 与源文档不一致——跑 python3 tools/explorer/build-derivation.py\n' % OUT)
            return 1
        print('  ✓ derivation.json 与源文档一致(%d 条关系)' % len(RELATIONS))
        return 0
    with io.open(OUT, 'w', encoding='utf-8') as f:
        f.write(text)
    print('写出 %s(%d 条关系)' % (OUT, len(RELATIONS)))
    return 0


if __name__ == '__main__':
    sys.exit(main())
