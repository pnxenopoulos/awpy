"""Public exports of awpy.plot."""

import pytest
from awpy import plot


@pytest.mark.parametrize(
    "module", ["maps", "players", "frames", "navigation", "heatmaps", "win_prob", "encounters"]
)
def test_plot_reexports_each_modules_public_api(module):
    feature = getattr(plot, module)
    for name in feature.__all__:
        assert getattr(plot, name) is getattr(feature, name)
