"""Apply the existing tenant provisioning and Alembic chain for one new account."""
import sys

from app import create_app
from db import db
from models.User import User
from runtime_identity import managed_mode
from utils.Multitenant import create_tenant_user_and_db


def provision(user_id):
    if not managed_mode():
        raise RuntimeError('Managed identity required')
    app = create_app()
    with app.app_context():
        if not app.config['ENABLE_REGISTER']:
            raise RuntimeError('Registration disabled')
        user = db.session.get(User, user_id)
        if not user or user.db_username is not None or user.db_password is not None:
            raise RuntimeError('Expected an unprovisioned account')
        create_tenant_user_and_db(user)


if __name__ == '__main__':
    try:
        provision(int(sys.argv[1]))
    except Exception:
        raise SystemExit('Tenant provisioning failed') from None
