"""Lexer condiviso: maschera Rust rigorosa e commenti C-like permissivi."""
import re

_RAW = re.compile(r'(?:br|r)(#*)"')
_RAW_COMMENTS = re.compile(r'(?:br|rb|r)(#{0,255})"')
_CHAR = re.compile(r"'(?:\\(?:u\{[0-9a-fA-F_]+\}|x[0-9a-fA-F]{2}|.)|[^'\\\n])'")
_CHAR_COMMENTS = re.compile(r"'(?:\\(?:x[0-9a-fA-F]{2}|u\{[0-9a-fA-F]{1,6}\}|.)|[^\\'\n])'")


def spans(source: str, *, comments: bool = False):
    """Intervalli di commenti/letterali, con offset e riga iniziale.

    Le guardie conservano i loro dialetti: l'estrattore C-like accetta
    anche rb, limita gli hash e termina su raw non chiusa; la maschera
    Rust rifiuta raw e blocchi non terminati.
    """
    i, line = 0, 1
    while i < len(source):
        end, kind = i, 'literal'
        if source.startswith('//', i):
            kind = 'line'
            end = source.find('\n', i)
            if end == -1:
                end = len(source)
        elif source.startswith('/*', i):
            kind, end, depth = 'block', i + 2, 1
            while end < len(source) and depth:
                if source.startswith('/*', end):
                    depth += 1
                    end += 2
                elif source.startswith('*/', end):
                    depth -= 1
                    end += 2
                else:
                    end += 1
            if depth and not comments:
                raise ValueError('commento Rust non terminato')
        else:
            raw = (_RAW_COMMENTS.match(source[i:i + 260]) if comments
                   else _RAW.match(source, i))
            if comments and i and (source[i - 1].isalnum() or source[i - 1] == '_'):
                raw = None
            if raw:
                stop = '"' + raw[1]
                closing = source.find(stop, i + len(raw[0]))
                if closing == -1:
                    if comments:
                        return
                    raise ValueError('raw string Rust non terminata')
                end = closing + len(stop)
            elif source[i] == '"':
                end = i + 1
                while end < len(source):
                    if source[end] == '\\':
                        end += 2
                    elif source[end] == '"':
                        end += 1
                        break
                    else:
                        end += 1
            elif source[i] == "'":
                char = (_CHAR_COMMENTS if comments else _CHAR).match(source, i)
                if char:
                    end = char.end()
        if end > i:
            yield kind, i, end, line
            line += source[i:end].count('\n')
            i = end
        else:
            line += source[i] == '\n'
            i += 1


def mask(source: str) -> str:
    """Nasconde commenti e letterali mantenendo offset e righe."""
    out = list(source)
    for _, start, end, _ in spans(source):
        for pos in range(start, end):
            if out[pos] != '\n':
                out[pos] = ' '
    return ''.join(out)


def comments(source: str):
    """Commenti (riga, testo), con il dialetto C-like della guardia."""
    for kind, start, end, line in spans(source, comments=True):
        if kind == 'line':
            yield line, source[start + 2:end].strip()
        elif kind == 'block':
            yield line, source[start + 2:max(start + 2, end - 2)].strip()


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

