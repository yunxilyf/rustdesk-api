"""地址簿领域服务。

客户端 API 与控制台 API 共用这里的权限、个人地址簿创建、标签同步和唯一性
规则，避免两个入口各自维护一套后逐渐分叉。
"""

import uuid

from django.db import IntegrityError, transaction
from django.db.models import Q
from django.utils.translation import gettext as _

from .models import (
    AddressBook,
    AddressBookMember,
    AddressBookPeer,
    AddressBookTag,
    DeviceGroup,
    RustDeskPeer,
    UserProfile,
)
from .tag_colors import normalize_color


class AddressBookError(Exception):
    """可直接映射为 HTTP 错误的领域异常。"""

    def __init__(self, message, *, status=400):
        super().__init__(message)
        self.message = message
        self.status = status


def ensure_personal_ab(user):
    """返回个人地址簿；锁住用户行后再检查，避免并发首登创建两份。"""
    with transaction.atomic():
        UserProfile.objects.select_for_update().only("pk").get(pk=user.pk)
        ab = AddressBook.objects.filter(owner=user, is_personal=True).order_by("id").first()
        if ab is not None:
            return ab
        try:
            with transaction.atomic():
                return AddressBook.objects.create(
                    guid=uuid.uuid4().hex,
                    owner=user,
                    name=("%s 的地址簿" % user.username)[:64],
                    is_personal=True,
                    rule=0,
                )
        except IntegrityError:
            # 数据库约束兜底：另一个事务已经创建，重新读取即可。
            ab = AddressBook.objects.filter(owner=user, is_personal=True).order_by("id").first()
            if ab is not None:
                return ab
            raise


def effective_permission(user, ab):
    """返回有效权限：0 无权限，1 只读，2 读写联系人，3 完全控制。"""
    if user.is_admin or ab.owner_id == user.id:
        return 3
    if ab.rule <= 0:
        return 0
    member = AddressBookMember.objects.filter(ab=ab, user=user).values_list("permission", flat=True).first()
    if member is None:
        return 0
    return max(0, min(3, int(member), int(ab.rule)))


def accessible_abs(user):
    """用户可读取的地址簿（含只读）。"""
    if user.is_admin:
        return AddressBook.objects.all()
    return AddressBook.objects.filter(Q(owner=user) | Q(members__user=user, rule__gt=0)).distinct()


def visible_abs(user):
    return accessible_abs(user).order_by("is_personal", "-updated_at")


def visible_rids(user):
    """当前用户可见的 rid：名下设备 + 可见地址簿中的联系人；管理员返回 None。"""
    if user.is_admin:
        return None
    rids = set(RustDeskPeer.objects.filter(uid=str(user.pk)).values_list("rid", flat=True))
    ab_ids = accessible_abs(user).values_list("id", flat=True)
    rids.update(AddressBookPeer.objects.filter(ab_id__in=ab_ids).values_list("rid", flat=True))
    return rids


def get_addressbook(user, guid, *, level=1):
    """返回 (地址簿, 状态码)；状态码为 None 表示成功，404 不存在，403 无权限。"""
    if not guid:
        return ensure_personal_ab(user), None
    ab = AddressBook.objects.filter(guid=guid).first()
    if ab is None:
        return None, 404
    if effective_permission(user, ab) < level:
        return None, 403
    return ab, None


def create_shared_ab(owner, name, note="", rule=0):
    """创建共享地址簿；名称在所有者范围内唯一，冲突交给数据库判定。"""
    name = (name or "").strip()[:64]
    if not name:
        raise AddressBookError(_("地址簿名称不能为空"))
    try:
        with transaction.atomic():
            if AddressBook.objects.filter(owner=owner, is_personal=False, name=name).exists():
                raise AddressBookError(_("地址簿名称已存在"), status=409)
            return AddressBook.objects.create(
                guid=uuid.uuid4().hex,
                owner=owner,
                name=name,
                note=(note or "")[:200],
                rule=max(0, min(3, int(rule or 0))),
                is_personal=False,
            )
    except IntegrityError as exc:
        raise AddressBookError(_("地址簿名称已存在"), status=409) from exc


def rename_shared_ab(ab, name):
    name = (name or "").strip()[:64]
    if not name:
        raise AddressBookError(_("地址簿名称不能为空"))
    if ab.is_personal:
        raise AddressBookError(_("个人地址簿不能改名"))
    try:
        with transaction.atomic():
            if AddressBook.objects.filter(owner=ab.owner, is_personal=False, name=name).exclude(pk=ab.pk).exists():
                raise AddressBookError(_("地址簿名称已存在"), status=409)
            ab.name = name
            ab.save(update_fields=["name", "updated_at"])
    except IntegrityError as exc:
        raise AddressBookError(_("地址簿名称已存在"), status=409) from exc
    return ab


def create_group(owner, name, note=""):
    name = (name or "").strip()[:64]
    if not name:
        raise AddressBookError(_("分组名称不能为空"))
    try:
        with transaction.atomic():
            if DeviceGroup.objects.filter(owner=owner, name=name).exists():
                raise AddressBookError(_("分组名称已存在"), status=409)
            return DeviceGroup.objects.create(
                guid=uuid.uuid4().hex,
                owner=owner,
                name=name,
                note=(note or "")[:200],
            )
    except IntegrityError as exc:
        raise AddressBookError(_("分组名称已存在"), status=409) from exc


def rename_group(group, name):
    name = (name or "").strip()[:64]
    if not name:
        raise AddressBookError(_("分组名称不能为空"))
    try:
        with transaction.atomic():
            if DeviceGroup.objects.filter(owner=group.owner, name=name).exclude(pk=group.pk).exists():
                raise AddressBookError(_("分组名称已存在"), status=409)
            group.name = name
            group.save(update_fields=["name", "updated_at"])
    except IntegrityError as exc:
        raise AddressBookError(_("分组名称已存在"), status=409) from exc
    return group


# ---------------------------------------------------------------------------
# 标签：AddressBookTag 是标签定义/颜色的唯一事实源；AddressBookPeer.tags 是为
# 兼容客户端协议保留的冗余成员列表。所有写操作都必须同时维护两者。
# ---------------------------------------------------------------------------


def normalize_tag_names(value):
    """把逗号字符串或数组归一成去重、有序、非空的标签名列表。"""
    if isinstance(value, str):
        parts = value.split(",")
    elif isinstance(value, (list, tuple)):
        parts = value
    else:
        parts = []
    names = []
    seen = set()
    for part in parts:
        name = str(part).strip()[:64]
        if not name or name in seen:
            continue
        seen.add(name)
        names.append(name)
    return names


def tags_text(value):
    return ",".join(normalize_tag_names(value))


def ensure_tag_rows(ab, names):
    """保证 peer 上出现的标签在定义表中都有对应行。"""
    for name in normalize_tag_names(names):
        AddressBookTag.objects.get_or_create(ab=ab, name=name, defaults={"color": normalize_color(0, name)})


def prepare_peer_tags(ab, value):
    """归一化标签、补齐定义行，返回应写入 peer.tags 的文本。"""
    names = normalize_tag_names(value)
    ensure_tag_rows(ab, names)
    return ",".join(names)


def _clean_tag_name(name):
    name = str(name or "").strip()
    if not name:
        raise AddressBookError(_("缺少标签名"))
    if len(name) > 64:
        raise AddressBookError(_("标签名过长"))
    return name


def add_tag(ab, name, color=None):
    name = _clean_tag_name(name)
    try:
        with transaction.atomic():
            tag, _created = AddressBookTag.objects.update_or_create(
                ab=ab, name=name, defaults={"color": normalize_color(color, name)}
            )
            return tag
    except IntegrityError as exc:
        raise AddressBookError(_("标签名已存在"), status=409) from exc


def update_tag_color(ab, name, color):
    name = str(name or "")
    tag = ab.tags.filter(name=name).first()
    if tag is None:
        raise AddressBookError(_("标签不存在"), status=404)
    tag.color = normalize_color(color, name)
    tag.save(update_fields=["color"])
    return tag


def rename_tag(ab, old, new):
    old = _clean_tag_name(old)
    new = _clean_tag_name(new)
    try:
        with transaction.atomic():
            tag = ab.tags.select_for_update().filter(name=old).first()
            if tag is None:
                raise AddressBookError(_("标签不存在"), status=404)
            if old == new:
                return tag
            if ab.tags.filter(name=new).exists():
                raise AddressBookError(_("标签名已存在"), status=409)
            tag.name = new
            tag.save(update_fields=["name"])
            for peer in ab.peers.only("id", "tags").iterator():
                names = normalize_tag_names(peer.tags)
                if old not in names:
                    continue
                peer.tags = ",".join(new if name == old else name for name in names)
                peer.save(update_fields=["tags", "updated_at"])
            return tag
    except IntegrityError as exc:
        raise AddressBookError(_("标签名已存在"), status=409) from exc


def delete_tags(ab, names):
    """删除标签定义，并从所有联系人上移除；返回实际删除的定义数。"""
    names = normalize_tag_names(names)
    if not names:
        return 0
    with transaction.atomic():
        deleted, _details = ab.tags.filter(name__in=names).delete()
        for peer in ab.peers.only("id", "tags").iterator():
            current = normalize_tag_names(peer.tags)
            remaining = [name for name in current if name not in names]
            if remaining == current:
                continue
            peer.tags = ",".join(remaining)
            peer.save(update_fields=["tags", "updated_at"])
        return deleted
