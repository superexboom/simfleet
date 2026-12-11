#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-or-later
"""Mirror verified GitHub release assets with transparent HTTP gzip."""

import gzip
import hashlib
from io import BytesIO
import json
import os
import re
import subprocess
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from urllib.error import HTTPError, URLError
from urllib.request import Request, urlopen


def read_digest(asset, data):
    digest = hashlib.sha256(data).hexdigest()
    if asset['digest'] != f'sha256:{digest}' or len(data) != asset['size']:
        raise ValueError(f"GitHub asset digest or length mismatch: {asset['name']}")
    return digest


def signed_manifest(key, path, digest, scratch):
    message = scratch / 'signing-input'
    message.write_bytes(f'simfleet-native-mirror-v1\n{path}\n{digest}\n'.encode('ascii'))
    signature = subprocess.check_output(
        ['openssl', 'pkeyutl', '-sign', '-rawin', '-inkey', str(key), '-in', str(message)]
    )
    return f'{digest}\n{signature.hex()}\n'.encode('ascii')


def read_public(endpoint, path, *, headers=None, limit=1025):
    alternate = endpoint.removesuffix('.myqcloud.com') + '.tencentcos.cn'
    for host in (endpoint, alternate, endpoint):
        try:
            with urlopen(Request(f'{host}/{path}', headers=headers or {}), timeout=12) as response:
                return response.headers, response.read(limit)
        except HTTPError as error:
            if error.code < 500:
                raise
            failure = error
        except (URLError, OSError) as error:
            failure = error
    raise failure


def public_manifest(endpoint, prefix, path):
    try:
        _, body = read_public(endpoint, f'{prefix}/{path}.mirror')
        return body
    except HTTPError as err:
        if err.code not in (403, 404):
            raise
        return None


def put_compressed(client, retry_client, bucket, key, payload):
    from qcloud_cos import CosClientError

    chunk_size = 1 << 20
    upload_id = client.create_multipart_upload(
        Bucket=bucket, Key=key, ContentType='application/octet-stream',
        ContentEncoding='gzip', CacheControl='public, max-age=86400',
    )['UploadId']

    def upload_part(item, uploader=client):
        part, offset = item
        # A seekable stream lets HTTP write in blocks and rewind on SDK retry.
        with BytesIO(payload[offset:offset + chunk_size]) as body:
            result = uploader.upload_part(Bucket=bucket, Key=key, UploadId=upload_id,
                                          PartNumber=part, Body=body, EnableMD5=True)
        return {'PartNumber': part, 'ETag': result['ETag']}

    try:
        offsets = list(enumerate(range(0, len(payload), chunk_size), start=1))
        committed, retry_parts = [], []
        with ThreadPoolExecutor(max_workers=4) as pool:
            requests = [(item, pool.submit(upload_part, item)) for item in offsets]
            for item, future in requests:
                try:
                    committed.append(future.result())
                except CosClientError:
                    retry_parts.append(item)
        if retry_parts:
            print(f'Retrying {len(retry_parts)} unfinished parts of {key} on the alternate COS domain', flush=True)
            with ThreadPoolExecutor(max_workers=2) as pool:
                committed.extend(pool.map(lambda item: upload_part(item, retry_client), retry_parts))
        committed.sort(key=lambda part: part['PartNumber'])
        client.complete_multipart_upload(Bucket=bucket, Key=key, UploadId=upload_id,
                                         MultipartUpload={'Part': committed})
    except Exception:
        try:
            client.abort_multipart_upload(Bucket=bucket, Key=key, UploadId=upload_id)
        except Exception as error:
            print(f'Could not abort incomplete upload: {type(error).__name__}', flush=True)
        raise


def sync(repo, engine, revision, client, retry_client, bucket, endpoint, prefix, scratch, key, selected=None):
    tag = f'engine-{engine}'
    result = subprocess.run(
        ['gh', 'api', f'repos/{repo}/releases/tags/{tag}'], capture_output=True, text=True
    )
    if result.returncode:
        failure = json.loads(result.stdout or '{}')
        if str(failure.get('status')) == '404':
            print(f'{tag} is not published yet')
            return
        raise RuntimeError(f'Cannot read {tag}: {result.stderr.strip()}')
    release = json.loads(result.stdout)
    if release['draft']:
        raise ValueError(f'{tag} is a draft')
    assets = {a['name']: a for a in release['assets'] if a['state'] == 'uploaded'}
    # Match only the current revision; publish any complete platform set.
    stem = f'{engine}-sfe{revision}'
    filenames = {
        'windows-v3': f'{stem}-v3.dll',
        'linux-baseline': f'lib{stem}.so',
        'linux-v3': f'lib{stem}-v3.so',
        'macos-arm64': f'lib{stem}.dylib',
    }

    def put(path, data, content_type):
        client.put_object(Bucket=bucket, Key=f'{prefix}/{path}', Body=data,
                          ContentType=content_type, CacheControl='public, max-age=86400',
                          EnableMD5=True)

    def mirror_one(name):
        names = (name, f'{name}.sha256', f'{name}.build.json')
        if not all(asset in assets for asset in names):
            return
        digest_field = assets[name]['digest'] or ''
        if not re.fullmatch(r'sha256:[0-9a-f]{64}', digest_field):
            raise ValueError(f'No GitHub digest for {name}')
        digest = digest_field.split(':')[1]
        path = f'{tag}/{name}'
        manifest = signed_manifest(key, path, digest, scratch)
        if public_manifest(endpoint, prefix, path) == manifest:
            print(f'{path} already mirrored', flush=True)
            return

        fetch = ['gh', 'release', 'download', tag, '-R', repo, '-D', str(scratch), '--clobber']
        for item in names:
            fetch.extend(['-p', item])
        subprocess.run(fetch, check=True)
        binary, checksum, build = ((scratch / item).read_bytes() for item in names)
        for item, data in zip(names, (binary, checksum, build)):
            read_digest(assets[item], data)
        if checksum.split()[0].decode('ascii') != digest:
            raise ValueError(f'Checksum sidecar does not match {name}')

        started = time.monotonic()
        compressed = gzip.compress(binary, compresslevel=6, mtime=0)
        print(f'{name}: gzip {len(binary)} -> {len(compressed)} bytes in {time.monotonic() - started:.2f}s', flush=True)
        put_compressed(client, retry_client, bucket, f'{prefix}/{path}', compressed)
        headers, magic = read_public(endpoint, f'{prefix}/{path}',
                                     headers={'Range': 'bytes=0-1', 'Accept-Encoding': 'gzip'}, limit=2)
        if headers.get('Content-Encoding') != 'gzip' or magic != b'\x1f\x8b':
            raise RuntimeError(f'COS did not serve gzip for {path}')
        put(f'{path}.sha256', checksum, 'text/plain')
        put(f'{path}.build.json', build, 'application/json')
        # A signed manifest makes this object eligible for client downloads.
        put(f'{path}.mirror', manifest, 'text/plain')
        if public_manifest(endpoint, prefix, path) != manifest:
            raise RuntimeError(f'COS did not serve the signed manifest for {path}')
        print(f'{path} mirrored', flush=True)

    failed = []
    for name in ([filenames[selected]] if selected else filenames.values()):
        try:
            mirror_one(name)
        except Exception as error:
            failed.append(name)
            print(f'{name}: {type(error).__name__}: {error}', flush=True)
    if failed:
        raise RuntimeError(f'COS sync failed for {", ".join(failed)}')


def main():
    from qcloud_cos import CosConfig, CosS3Client

    engine = os.environ['ENGINE']
    revision = os.environ['REVISION']
    if not re.fullmatch(r'[0-9a-f]{12}', engine) or not re.fullmatch(r'[0-9]+', revision):
        raise ValueError('Invalid engine or revision')
    bucket = os.environ['COS_BUCKET']
    region = os.environ['COS_REGION']
    endpoint = f'https://{bucket}.cos.{region}.myqcloud.com'
    credentials = {'SecretId': os.environ['COS_SECRET_ID'], 'SecretKey': os.environ['COS_SECRET_KEY']}
    config = CosConfig(Region=region, Timeout=20, AutoSwitchDomainOnRetry=True, **credentials)
    s3 = CosS3Client(config, retry=2)
    alternate = f'{bucket}.cos.{region}.tencentcos.cn'
    retry_config = CosConfig(Region=region, Domain=alternate, Timeout=30, **credentials)
    retry_s3 = CosS3Client(retry_config, retry=2)
    with tempfile.TemporaryDirectory() as tmp:
        scratch = Path(tmp)
        key = scratch / 'signing-key.pem'
        key.touch(mode=0o600)
        key.write_text(os.environ['MIRROR_SIGNING_KEY'].strip() + '\n', encoding='ascii')
        sync(os.environ['GITHUB_REPOSITORY'], engine, revision, s3, retry_s3, bucket, endpoint,
             'releases', scratch, key, os.environ.get('COS_ASSET'))


if __name__ == '__main__':
    main()
