"""Per-account source overrides, separate from the shared library."""

import sqlalchemy as sa
from alembic import op

revision = "a81eb6e2fa04"
down_revision = "9b8c3d1f6a20"
branch_labels = depends_on = None


def upgrade():
    op.create_table(
        "recording_preferences",
        sa.Column("user_id", sa.Integer(), sa.ForeignKey("users.id", ondelete="CASCADE"), primary_key=True),
        sa.Column("ref", sa.String(512), primary_key=True),
        sa.Column("candidate_json", sa.JSON(), nullable=False),
    )


def downgrade():
    op.drop_table("recording_preferences")
