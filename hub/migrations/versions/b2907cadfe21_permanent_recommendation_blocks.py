"""A recommendation restriction may remain active until the listener removes it."""
import sqlalchemy as sa
from alembic import op

revision = "b2907cadfe21"
down_revision = "a81eb6e2fa04"
branch_labels = depends_on = None


def upgrade():
    with op.batch_alter_table("recommendation_pauses") as batch:
        batch.alter_column("expires_at", existing_type=sa.DateTime(), nullable=True)


def downgrade():
    op.execute("DELETE FROM recommendation_pauses WHERE expires_at IS NULL")
    with op.batch_alter_table("recommendation_pauses") as batch:
        batch.alter_column("expires_at", existing_type=sa.DateTime(), nullable=False)
