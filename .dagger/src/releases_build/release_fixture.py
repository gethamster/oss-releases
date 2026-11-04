"""Opt-in publication/deployment qualification over S3-compatible storage."""
import dagger
from dagger import dag

PYTHON = "python@sha256:9ba6d8cbebf0fb6546ae71f2a1c14f6ffd2fdab83af7fa5669734ef30ad48844"

# This script lives in the approved recipe and reads credentials only from
# Dagger Secret mounts. It never prints request authorization or secret values.
SCRIPT = r'''
import datetime, hashlib, hmac, json, pathlib, sys, urllib.error, urllib.parse, urllib.request
phase, execution, variables = sys.argv[1], json.loads(sys.argv[2]), json.loads(sys.argv[3])
secret = lambda name: pathlib.Path('/run/secrets/' + name).read_text()
access, key, token = secret('access'), secret('key'), secret('token')
assert hashlib.sha256(token.encode()).hexdigest() == variables['EXPECTED_' + phase.upper() + '_TOKEN_SHA256']
endpoint, bucket, prefix = variables['S3_ENDPOINT'].rstrip('/'), variables['S3_BUCKET'], variables['S3_PREFIX'].strip('/')
def request(method, object_key, data=b''):
    path = '/' + bucket + '/' + object_key
    uri = urllib.parse.quote(path, safe='/~')
    host = urllib.parse.urlparse(endpoint).netloc
    now = datetime.datetime.now(datetime.timezone.utc)
    stamp, date = now.strftime('%Y%m%dT%H%M%SZ'), now.strftime('%Y%m%d')
    digest = hashlib.sha256(data).hexdigest()
    headers = {'host':host, 'x-amz-content-sha256':digest, 'x-amz-date':stamp}
    if method == 'PUT': headers['if-none-match'] = '*'
    names = ';'.join(sorted(headers))
    canonical = method + '\n' + uri + '\n\n' + ''.join(k + ':' + headers[k] + '\n' for k in sorted(headers)) + '\n' + names + '\n' + digest
    scope = date + '/auto/s3/aws4_request'
    to_sign = 'AWS4-HMAC-SHA256\n' + stamp + '\n' + scope + '\n' + hashlib.sha256(canonical.encode()).hexdigest()
    signing = ('AWS4' + key).encode()
    for part in [date, 'auto', 's3', 'aws4_request']: signing = hmac.new(signing, part.encode(), hashlib.sha256).digest()
    headers['Authorization'] = 'AWS4-HMAC-SHA256 Credential=' + access + '/' + scope + ', SignedHeaders=' + names + ', Signature=' + hmac.new(signing, to_sign.encode(), hashlib.sha256).hexdigest()
    with urllib.request.urlopen(urllib.request.Request(endpoint + uri, data=data if method=='PUT' else None, method=method, headers=headers), timeout=120) as response:
        return response.read()
def read(object_key):
    try: return request('GET', object_key)
    except urllib.error.HTTPError as error:
        if error.code == 404: return None
        raise
def immutable(object_key, data):
    prior = read(object_key)
    if prior is None:
        try: request('PUT', object_key, data)
        except urllib.error.HTTPError as error:
            if error.code != 412: raise
    assert read(object_key) == data, 'Destination bytes conflict'
for artifact in execution['artifacts']:
    data = pathlib.Path('/artifacts', artifact['name']).read_bytes()
    assert len(data) == artifact['size'] and hashlib.sha256(data).hexdigest() == artifact['sha256']
    object_key = prefix + '/objects/' + artifact['sha256']
    if phase == 'publication': immutable(object_key, data)
    else: assert read(object_key) == data, 'Published artifact differs'
if phase == 'deployment':
    manifest = json.dumps({'operation_id':execution['operation_id'], 'build_id':execution['build_id'], 'artifacts':execution['artifacts'], 'proof':hmac.new(token.encode(), execution['operation_id'].encode(), hashlib.sha256).hexdigest()}, sort_keys=True).encode()
    object_key = prefix + '/deployments/' + execution['operation_id'] + '.json'
    prior = read(object_key)
    immutable(object_key, manifest)
    if prior is None and variables.get('FAIL_AFTER_DEPLOYMENT_WRITE') == '1':
        print('Deployment write completed; simulating a lost completion response', flush=True)
        raise SystemExit(42)
    print('Deployment reconciled without rewriting its immutable manifest')
else: print('Publication verified immutable artifact bytes')
'''


async def run(phase: str, platform: str, artifacts: dagger.Directory, execution: str,
              variables: str, access_key_id: dagger.Secret, secret_access_key: dagger.Secret,
              phase_token: dagger.Secret, secret_versions: str) -> str:
    return await (dag.container(platform=dagger.Platform(platform)).from_(PYTHON)
                  .with_directory('/artifacts', artifacts)
                  .with_new_file('/recipe.py', SCRIPT)
                  .with_mounted_secret('/run/secrets/access', access_key_id)
                  .with_mounted_secret('/run/secrets/key', secret_access_key)
                  .with_mounted_secret('/run/secrets/token', phase_token)
                  .with_env_variable('SECRET_VERSIONS', secret_versions)
                  .with_exec(['python', '/recipe.py', phase, execution, variables]).stdout())
