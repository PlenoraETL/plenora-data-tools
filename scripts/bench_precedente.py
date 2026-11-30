"""Scarica l'ultima baseline del medesimo workflow e ramo (anche da run rosso)."""
import io
import json
import os
from pathlib import Path
import urllib.request
from urllib.parse import urlsplit
import zipfile


class ArtifactRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        redirected = super().redirect_request(req, fp, code, msg, headers, newurl)
        if redirected is not None and urlsplit(req.full_url).netloc != urlsplit(newurl).netloc:
            redirected.remove_header('Authorization')
        return redirected


def main():
    base = f'https://api.github.com/repos/{os.environ["GITHUB_REPOSITORY"]}'

    def get(url):
        request = urllib.request.Request(url, headers={
            'Authorization': f'Bearer {os.environ["GH_TOKEN"]}',
            'Accept': 'application/vnd.github+json',
        })
        with urllib.request.build_opener(ArtifactRedirect()).open(request, timeout=60) as response:
            return response.read()

    run_id = int(os.environ['GITHUB_RUN_ID'])
    current = json.loads(get(f'{base}/actions/runs/{run_id}'))
    for page in range(1, 101):
        artifacts = json.loads(get(f'{base}/actions/artifacts?name=data-tools-bench-v1&per_page=100&page={page}'))['artifacts']
        if not artifacts:
            print('Prima baseline: nessun artefatto precedente compatibile disponibile')
            return
        for artifact in artifacts:
            run = artifact['workflow_run']
            if artifact['expired'] or run['id'] >= run_id or run['head_branch'] != current['head_branch']:
                continue
            source = json.loads(get(f'{base}/actions/runs/{run["id"]}'))
            if source['workflow_id'] != current['workflow_id']:
                continue
            with zipfile.ZipFile(io.BytesIO(get(artifact['archive_download_url']))) as archive:
                content = archive.read('current.json')
            Path('target/bench').mkdir(parents=True, exist_ok=True)
            Path('target/bench/previous.json').write_bytes(content)
            print(f'Baseline: run {run["id"]}, SHA {run["head_sha"]}, artefatto {artifact["id"]}')
            return
    raise RuntimeError('Ricerca baseline oltre 10000 artefatti: non assumere assenza')


if __name__ == '__main__':
    main()
