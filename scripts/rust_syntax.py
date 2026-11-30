"""Lexer minimale condiviso dalla guardia delle conversioni temporali."""
import re


def mask(source: str) -> str:
    """Nasconde commenti e letterali mantenendo offset e righe."""
    out = list(source)
    i = 0
    while i < len(source):
        end = i
        if source.startswith("//", i):
            end = source.find("\n", i)
            if end == -1:
                end = len(source)
        elif source.startswith("/*", i):
            end, depth = i + 2, 1
            while end < len(source) and depth:
                if source.startswith("/*", end):
                    depth += 1
                    end += 2
                elif source.startswith("*/", end):
                    depth -= 1
                    end += 2
                else:
                    end += 1
            if depth:
                raise ValueError("commento Rust non terminato")
        else:
            raw = re.compile(r'(?:br|r)(#*)"').match(source, i)
            if raw:
                stop = '"' + raw[1]
                closing = source.find(stop, i + len(raw[0]))
                if closing == -1:
                    raise ValueError("raw string Rust non terminata")
                end = closing + len(stop)
            elif source[i] == '"':
                end = i + 1
                while end < len(source):
                    if source[end] == "\\":
                        end += 2
                    elif source[end] == '"':
                        end += 1
                        break
                    else:
                        end += 1
            elif source[i] == "'":
                char = re.match(r"'(?:\\(?:u\{[0-9a-fA-F_]+\}|x[0-9a-fA-F]{2}|.)|[^'\\\n])'", source[i:])
                if char:
                    end = i + len(char[0])
        if end > i:
            for pos in range(i, end):
                if out[pos] != "\n":
                    out[pos] = " "
            i = end
        else:
            i += 1
    return "".join(out)



def closing(code: str, opening: int, left: str = "{", right: str = "}") -> int:
    depth = 1
    for end in range(opening + 1, len(code)):
        depth += (code[end] == left) - (code[end] == right)
        if not depth:
            return end + 1
    raise ValueError("delimitatore Rust non terminato")



def body_start(code: str, start: int) -> int:
    """Salta firme con array, generici e parentesi prima del corpo."""
    parens = brackets = 0
    for pos in range(start, len(code)):
        char = code[pos]
        if char == "(":
            parens += 1
        elif char == ")":
            parens -= 1
        elif char == "[":
            brackets += 1
        elif char == "]":
            brackets -= 1
        elif not parens and not brackets:
            if char == ";":
                return -1
            if char == "{":
                return pos
    return -1

