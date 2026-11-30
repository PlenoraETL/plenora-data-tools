"""Materializza e verifica l'unica fonte dei contratti di famiglia."""
import hashlib
import strict_json
from pathlib import Path
import subprocess

ROOT = Path(__file__).resolve().parents[1]
CHECKOUT = ROOT / 'target/contratti'


def prepare(fresh=False):
    """Verifica il pin e il worktree prima di leggere o eseguire contratti.

    Un checkout modificato si rifiuta, non si ripara. `fresh` lo ricrea da
    zero prima della verifica: serve alla CI, dove la cache di `target/`
    restaura il checkout di un run precedente.
    """
    from genera_manifesto_adozione import verifica_checkout
    if fresh and CHECKOUT.exists():
        import shutil
        shutil.rmtree(CHECKOUT)
    adoption = strict_json.loads((ROOT / 'crates/plenora-cli/adozione.json').read_text('utf-8'))
    source = adoption['contracts_source']
    if not CHECKOUT.exists():
        subprocess.run(['git', 'clone', '--no-checkout', source['repository'], str(CHECKOUT)], check=True)
        subprocess.run(['git', '-C', str(CHECKOUT), 'checkout', '--detach', source['revision']], check=True)
    current = subprocess.check_output(['git', '-C', str(CHECKOUT), 'rev-parse', 'HEAD']).decode().strip()
    verifica_checkout(CHECKOUT, current)
    if current != source['revision']:
        subprocess.run(['git', '-C', str(CHECKOUT), 'fetch', 'origin', source['revision']], check=True)
        subprocess.run(['git', '-C', str(CHECKOUT), 'checkout', '--detach', source['revision']], check=True)
    verifica_checkout(CHECKOUT, source['revision'])
    tree = subprocess.check_output(['git', '-C', str(CHECKOUT), 'ls-tree', '-r', '-z', '--full-tree', 'HEAD'])
    if hashlib.sha256(tree).hexdigest() != adoption['contracts_tree_sha256']:
        raise ValueError('impronta del checkout diversa dal pin')
    return CHECKOUT


if __name__ == '__main__':
    import sys
    print(prepare(fresh='--fresh' in sys.argv[1:]))
