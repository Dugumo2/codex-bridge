// 找出没有配英文的中文文字：TypeScript 按语法树查，Rust 按字面量和外层调用名查。只供测试使用。

import ts from "typescript";

const CHINESE = /[\p{Script=Han}\u3000-\u303f\uff00-\uffef]/u;

/** tr 的第一个参数是中文、第二个是英文；其余位置的字符串不得含中文。正则用来匹配外来文字，不查。 */
export function untranslatedTypeScript(name: string, source: string): string[] {
  const file = ts.createSourceFile(name, source, ts.ScriptTarget.Latest, true);
  const found: string[] = [];
  const visit = (node: ts.Node): void => {
    if (ts.isCallExpression(node) && node.expression.getText(file) === "tr") {
      for (const argument of node.arguments.slice(1)) visit(argument);
      return;
    }
    const text = ts.isStringLiteralLike(node) || ts.isTemplateHead(node) || ts.isTemplateMiddleOrTemplateTail(node) ? node.text : "";
    if (CHINESE.test(text)) found.push(`${name}:${file.getLineAndCharacterOfPosition(node.getStart(file)).line + 1} ${text}`);
    ts.forEachChild(node, visit);
  };
  visit(file);
  return found;
}

/** 内部日志、断言和拿来匹配外来文字的地方不给用户看，保留中文。 */
const INTERNAL = /^(tracing::\w+!|(debug_)?assert\w*!|unreachable!|panic!|matches!|expect|Action::(Warn|Debug)|self\.drop_request|\w*\.?write_str)$/;

interface Call { name: string; argument: number }

export function untranslatedRust(name: string, source: string): string[] {
  // 单元测试放在文件末尾的 mod 里。
  const code = source.split(/^#\[cfg\(test\)\]\r?\n(?:pub\(crate\) )?mod \w+ \{/m)[0]!;
  const found: string[] = [];
  const calls: Call[] = [];
  const token = /\/\/[^\n]*|\/\*[\s\S]*?\*\/|\bb?r(#*)"[\s\S]*?"\1|b?"(?:[^"\\]|\\[\s\S])*"|'(?:[^'\\\n]|\\[^\n]{1,8}?)'|[()[\]{},]/g;
  for (let match = token.exec(code); match; match = token.exec(code)) {
    const text = match[0];
    if (/^[([{]$/.test(text)) calls.push({ name: text === "(" ? /((?:[\w.]|::)+!?)\s*$/.exec(code.slice(Math.max(0, match.index - 80), match.index))?.[1] ?? "" : "", argument: 0 });
    else if (/^[)\]}]$/.test(text)) calls.pop();
    else if (text === ",") { const last = calls.at(-1); if (last) last.argument++; }
    else if (/^(b?r?#*"|b")/.test(text) && CHINESE.test(text)) {
      const translated = calls.some((call) => /(^|::)trf?!?$/.test(call.name) && call.argument === 0);
      const internal = calls.some((call) => INTERNAL.test(call.name) || /\.expect$/.test(call.name));
      if (!translated && !internal) found.push(`${name}:${code.slice(0, match.index).split("\n").length} ${text}`);
    }
  }
  return found;
}
