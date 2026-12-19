"""Executed via stdin inside the disposable CI network, never against a live API."""
import json
import os
import secrets
import uuid
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from urllib.error import HTTPError
from urllib.request import Request, urlopen

import jwt

from app import create_app


if os.environ.get('CI') != 'true' or os.environ.get('DATABASE_NAME') != 'wallettracker_ci':
    raise SystemExit('Disposable image test required')


def request(path, body=None, token=None, expected=200):
    headers = {'Content-Type': 'application/json'}
    if token:
        headers['Authorization'] = 'Bearer ' + token
    data = None if body is None else json.dumps(body).encode()
    req = Request('http://wallettracker-ci-api:5000/api/' + path, data, headers)
    try:
        response = urlopen(req, timeout=70)
    except HTTPError as error:
        response = error
    with response:
        assert response.headers['Cache-Control'] == 'no-store'
        if expected is None:
            return response.status
        assert response.status == expected, (path, response.status)
        return json.load(response)


def account():
    credentials = dict(username=uuid.uuid4().hex, password=secrets.token_urlsafe(24))
    request('v2/register', credentials, expected=201)
    with create_app().test_client() as reference:
        # Verify Rust's PBKDF2 format using the old Python login and rotate
        # that session on the new API without changing its identity.
        response = reference.post('/api/v2/login', json=credentials)
        assert response.status_code == 200
        previous = response.get_json()
    rotated = request('v2/refresh', {'refresh_token': previous['refresh_token']})
    assert rotated['user_id'] == previous['user_id']
    request('v2/logout', {}, rotated['access_token'])
    return request('v2/login', credentials)


def mutation(kind, **payload):
    return dict(id=str(uuid.uuid4()), operation_id=str(uuid.uuid4()), kind=kind,
                base_version=0, deleted=False, payload=payload)


request('v1/login/', {}, expected=410)
request('v2/sync', expected=401)
login = account()
access = login['access_token']
claims = jwt.decode(access, Path(os.environ['WALLET_TRACKER_PUBLIC_KEY_FILE']).read_bytes(),
                    algorithms=['RS256'], issuer='wallettracker', audience='wallettracker-v2')
assert claims['sub'] == login['user_id'] and claims['exp'] - claims['iat'] == 300
python_access = jwt.encode(claims, Path(os.environ['WALLET_TRACKER_PRIVATE_KEY_FILE']).read_bytes(), algorithm='RS256')
assert 'EUR' in request('v2/properties', token=python_access)['currencies']


def push(*ops, expected=200):
    return request('v2/sync', {'operations': ops}, access, expected)


category = mutation('category', name='Café 💰')
other = dict(category, operation_id=str(uuid.uuid4()), payload={'name': 'Second'})
with ThreadPoolExecutor(max_workers=2) as pool:
    results = list(pool.map(push, [category, other]))
assert sorted(r['results'][0]['status'] for r in results) == ['applied', 'conflict']
assert push(category) == results[0] and push(other) == results[1]
with create_app().test_client() as reference:
    retry = reference.post('/api/v2/sync', json={'operations': [category]},
                           headers={'Authorization': 'Bearer ' + access})
    assert retry.status_code == 200 and retry.get_json() == results[0]
push(dict(category, payload={'name': 'Changed'}), expected=400)
expense = mutation('expense', category_id=category['id'], date='2024-02-29',
                   description='Meal', amount_minor=99999999999)
push(expense, mutation('bill', amount_minor=1.5), expected=400)
assert request('v2/sync', token=access)['cursor'] == 1
assert push(expense)['results'][0]['record']['payload']['amount_minor'] == 99999999999
page = request('v2/sync?limit=1', token=access)
assert page['cursor'] == 1 and page['has_more']
assert request('v2/sync?cursor=1', token=access)['records'][0]['id'] == expense['id']
push(dict(category, operation_id=str(uuid.uuid4()), deleted=True, base_version=1), expected=400)
second = account()['access_token']
assert not request('v2/sync', token=second)['records']
request('v2/sync', {'operations': [expense]}, second, 400)
request('v2/logout', {}, second)
request('v2/properties', token=second, expected=401)


def rotate(_):
    return request('v2/refresh', {'refresh_token': login['refresh_token']}, expected=None)


with ThreadPoolExecutor(max_workers=2) as pool:
    assert sorted(pool.map(rotate, range(2))) == [200, 401]
request('v2/sync', token=access, expected=401)
