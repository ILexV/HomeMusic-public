"""Artist subscriptions and account-wide delivery history, independent of read marks."""
import sqlalchemy as sa
from alembic import op

revision = "c3918dbe0a32"
down_revision = "b2907cadfe21"
branch_labels = depends_on = None


def upgrade():
    op.create_table(
        "artist_subscriptions",
        sa.Column("user_id", sa.Integer(), sa.ForeignKey("users.id", ondelete="CASCADE"), primary_key=True),
        sa.Column("ref", sa.String(64), primary_key=True),
        sa.Column("name", sa.String(512), nullable=False),
        sa.Column("subscribed_at", sa.DateTime(), nullable=False),
        sa.Column("baseline_refs", sa.JSON(), nullable=False),
        sa.Column("checked_at", sa.DateTime()),
    )
    op.create_table(
        "release_notifications",
        sa.Column("user_id", sa.Integer(), sa.ForeignKey("users.id", ondelete="CASCADE"), primary_key=True),
        sa.Column("ref", sa.String(64), primary_key=True),
        sa.Column("artist_ref", sa.String(64), nullable=False),
        sa.Column("artist", sa.String(512), nullable=False),
        sa.Column("title", sa.String(1024), nullable=False),
        sa.Column("release_date", sa.Date(), nullable=False),
        sa.Column("claimed_at", sa.DateTime(), nullable=False),
    )
    op.create_index("ix_release_notifications_user_claimed", "release_notifications", ["user_id", "claimed_at"])


def downgrade():
    op.drop_table("release_notifications")
    op.drop_table("artist_subscriptions")
